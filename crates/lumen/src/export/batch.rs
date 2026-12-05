//! Batch script export: prescanned, LPT-scheduled export of many SWFs on one pool of
//! large-stack workers. Heavy SWFs are sharded into pack micro-batches that share one
//! prepared, read-only owner per SWF; every rendered file is streamed to disk at once and
//! the number of heavy SWFs in flight is bounded.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use super::inspection::inventory::{InputId, InputView, PackView, Selection};
use super::inspection::report::raw;
use super::inspection::{BatchInspectionReport, Coverage, InputArtifacts, InputPlan, InspectionStats, ObservedCounts, PackExecKind, SerialPack, ast_coverage, ast_diagnostics, ast_usable, execute_serial, failed_diag, finalize_report, match_plan, plan_panic_message, plan_serial};
use super::unique_pack_path;
use super::{pack_rel_path, parse_abc_tags_counted, prepare_selected_dirs, write_exported_fast, AstVisit, Exporter, Kind, ScriptAst};
use crate::abc::decomp::ctx::{Config, Ctx};
use crate::abc::decomp::names::{allocates_ident, embed_stem, is_valid_name, strip_api_mark, Dotted, Idents as IdentsPool};
use crate::abc::decomp::pool::BigStackPool;
use crate::abc::decomp::script::{self, Pack, PackAst};
use crate::abc::decomp::SwfContext;
use crate::abc::Abc;
use crate::Swf;

/// SWFs with more method bodies than this are sharded into pack micro-batches; all others
/// keep the whole-SWF export path.
const PACK_SHARD_MIN_BODIES: usize = 500;
/// Target size of one pack micro-batch; the last chunk of a SWF may be smaller.
const PACKS_PER_MICRO_BATCH: usize = 12;
/// Soft cap on the raw bytecode of the sharded SWFs in flight at once (their decoded ABCs,
/// type indexes and identifier pools scale with it). One SWF is always admitted, however
/// large, so the batch never stalls.
const MAX_ACTIVE_HEAVY_BYTECODE_BYTES: u64 = 1_500_000;

/// One entry of a batch: a SWF file and the relative directory under the output root that
/// receives its scripts (`<key>/scripts/...`).
///
/// The key is used as given: the caller must validate that it is a relative path of plain
/// components that stays under the output root and does not overlap another key's scripts
/// folder (the CLI manifest parser does this).
#[derive(Debug, Clone)]
pub struct BatchInput {
    pub input: PathBuf,
    pub key: String,
}

/// Outcome of one SWF's export.
#[derive(Debug)]
pub struct BatchOutcome {
    /// Script files written.
    pub files: usize,
    /// Per-asset export errors (the SWF itself parsed fine).
    pub errors: Vec<String>,
}

/// Result of one batch entry, in input order: the caller pairs it with its `BatchInput`.
#[derive(Debug)]
pub struct BatchItemResult {
    /// Method bodies of the SWF's ABC tags; 0 for SWFs without ABC tags.
    pub method_bodies: usize,
    /// Total bytecode bytes of those bodies.
    pub bytecode_bytes: u64,
    /// From the prescan phase start to this SWF's output completion, queue wait included;
    /// for a failed read or parse, up to the failure.
    pub elapsed: Duration,
    /// `Err` when reading or parsing the SWF failed; the batch continues with other inputs.
    pub outcome: Result<BatchOutcome, String>,
}

impl BatchOutcome {
    /// The outcome of one exported SWF, with its per-file errors in a stable order so the same
    /// input reports them the same on one worker and on many.
    fn new(files: usize, mut errors: Vec<String>) -> Self {
        errors.sort();
        BatchOutcome { files, errors }
    }
}

/// Actual input read/parse work of one batch phase, counted where it happens. A read or a
/// `Swf::parse` counts when the call was made (failures included); an ABC counts when its
/// payload parsed (a failing payload reports its attempt as a parse diagnostic instead).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Rounds {
    /// `std::fs::read` calls on input files.
    pub input_reads: u64,
    /// `Swf::parse` calls on input bytes.
    pub swf_parses: u64,
    /// ABCs parsed to completion.
    pub abc_parses: u64,
}

/// Accumulator of one phase's [`Rounds`]; the prescan and the scheduled phase keep separate
/// ones, so the two rounds never share a number.
#[derive(Default)]
struct RoundsAcc([std::sync::atomic::AtomicU64; 3]);

impl RoundsAcc {
    fn read(&self) {
        self.0[0].fetch_add(1, AtomicOrdering::Relaxed);
    }

    fn swf(&self) {
        self.0[1].fetch_add(1, AtomicOrdering::Relaxed);
    }

    fn abc(&self, n: usize) {
        self.0[2].fetch_add(n as u64, AtomicOrdering::Relaxed);
    }

    fn snapshot(&self) -> Rounds {
        Rounds {
            input_reads: self.0[0].load(AtomicOrdering::Relaxed),
            swf_parses: self.0[1].load(AtomicOrdering::Relaxed),
            abc_parses: self.0[2].load(AtomicOrdering::Relaxed),
        }
    }
}

/// Statistics of one `batch` run.
#[derive(Debug)]
pub struct BatchStats {
    /// Wall clock of the prescan phase: read, `Swf::parse`, ABC tag parse and weighting.
    /// It builds no type index and no SWF context, and keeps nothing but the weights.
    pub prescan: Duration,
    /// Wall clock of the scheduled export phase (load, plan, pack shards and whole-SWF tasks).
    pub export: Duration,
    /// Total wall clock.
    pub wall: Duration,
    /// One result per input, in input order.
    pub results: Vec<BatchItemResult>,
    /// The prescan round's actual reads and parses; zero for a one-worker pass.
    pub prescan_rounds: Rounds,
    /// The scheduled phase's actual reads and parses, one load per served input (the
    /// inspection job's load decodes through the raw inventory; the count stays one round).
    pub execute_rounds: Rounds,
}

/// Result of [`batch_visit_asts`]: the write-free batch run's statistics and, per input in
/// input order, the AST visits collected for that SWF. A failed load leaves its visit list
/// empty; a successful SWF with nothing to visit does too. `batch.results[i].outcome` still
/// reports the per-input errors, and its `BatchOutcome::files` is always 0.
pub struct BatchAstStats<R> {
    pub batch: BatchStats,
    pub visits: Vec<Vec<AstVisit<R>>>,
}

/// One script's AST visit with the per-input AST order key: packs sort by their serial pack
/// order, and the AS1/2 tail always follows them in export path order.
type AstKey = (usize, usize);
/// Per-input AST visits collected by the parallel workers, sorted once at the end.
type AstSlots<A> = Vec<Mutex<Vec<(AstKey, AstVisit<A>)>>>;

/// One batch operation: write script text, visit each script's AST, or run a planned
/// inspection.
///
/// The `SELECTIVE` and `VISITS` constants select which scheduler branch a run compiles to,
/// so the write modes never allocate AST state and the visitor mode never builds text or
/// touches an output directory.
trait BatchJob: Sync {
    /// AST value collected per script; `()` for write jobs.
    type Ast: Send;
    /// Only filtered AS3 packs are exported, and no AS1/2 scripts at all.
    const SELECTIVE: bool;
    /// No source text is built and nothing is written.
    const VISITS: bool;

    /// The job's deobfuscation setting, for the hooks the scheduler runs for it.
    fn deobfuscate(&self) -> bool;

    /// The output root for write jobs; `None` for visitor jobs.
    fn root(&self) -> Option<&Path> {
        None
    }

    /// Whether the filter selects this pack. Only called when `SELECTIVE` is true, by
    /// [`BatchJob::plan`]'s default.
    fn wanted(&self, key: &str, path: &str) -> bool {
        let _ = (key, path);
        true
    }

    /// Loads one input for the scheduled phase: read, `Swf::parse`, ABC parse. The default is
    /// the plain parse every write and visit job shares; the inspection job decodes through
    /// the raw inventory instead, so the scheduled round's single ABC parse carries the
    /// evidence notes and the plan is built there.
    fn load(&self, path: &Path, index: usize, key: &str, rounds: &RoundsAcc) -> Result<LoadedSwf, String> {
        let _ = (index, key);
        load_guarded(path, "load", rounds)
    }

    /// Builds the shared owner and the pack plan of one admitted heavy input. The default is
    /// the scheduler's own full planning (index, enumeration, weights, shard-safety check);
    /// a job whose load already planned maps its own plan instead.
    fn prepared(&self, loaded: LoadedSwf) -> Result<PreparedPlan, LoadedSwf> {
        prepare_with(loaded, self.deobfuscate(), !Self::SELECTIVE)
    }

    /// Decides which of the input's serially planned packs run; only called when `SELECTIVE`.
    /// Returns the keep-flag per planned pack (in plan order) and error strings that join the
    /// input's outcome. `plan` carries what this input's load produced.
    fn plan(&self, index: usize, key: &str, packs: &[PackPlan], plan: Option<&InputPlan>) -> (Vec<bool>, Vec<String>) {
        let _ = (index, plan);
        (packs.iter().map(|p| self.wanted(key, &p.path)).collect(), Vec::new())
    }

    /// A guarded scheduler phase of this input panicked after its load succeeded (its
    /// `prepare`, a pack micro-batch, or the whole-SWF export): the phase and the panic
    /// message join the input's own records where its report assembly reads them. The
    /// scheduler's outcome error is unaffected. Default: nothing — the write and plain visit
    /// jobs keep only that outcome.
    fn panicked(&self, index: usize, phase: &str, message: &str) {
        let _ = (index, phase, message);
    }

    /// Whole-SWF serial path.
    fn whole(&self, index: usize, loaded: LoadedSwf, key: &str) -> (usize, Vec<String>, Vec<AstVisit<Self::Ast>>);
    /// One pack micro-batch; pack visits keep their serial `PackPlan.order`.
    fn packs(&self, index: usize, prepared: &Prepared, chunk: &[PackPlan], key: &str, scripts_dir: Option<&Path>) -> (usize, Vec<String>, Vec<(usize, AstVisit<Self::Ast>)>);
    /// AS1/2 tail of a sharded SWF.
    fn as2(&self, index: usize, swf: &Swf, key: &str, target: Option<&Path>) -> (usize, Vec<String>, Vec<AstVisit<Self::Ast>>);
}

/// The unchanged full batch: every AS3 pack and the AS1/2 tail are rendered and written.
struct FullWrite<'a> {
    root: &'a Path,
    deobfuscate: bool,
}

impl BatchJob for FullWrite<'_> {
    type Ast = ();
    const SELECTIVE: bool = false;
    const VISITS: bool = false;

    fn deobfuscate(&self) -> bool {
        self.deobfuscate
    }

    fn root(&self) -> Option<&Path> {
        Some(self.root)
    }

    fn whole(&self, _index: usize, loaded: LoadedSwf, key: &str) -> (usize, Vec<String>, Vec<AstVisit<()>>) {
        let BatchOutcome { files, errors } = export_loaded(loaded, key, self.root, self.deobfuscate);
        (files, errors, Vec::new())
    }

    fn packs(&self, _index: usize, prepared: &Prepared, chunk: &[PackPlan], _key: &str, scripts_dir: Option<&Path>) -> (usize, Vec<String>, Vec<(usize, AstVisit<()>)>) {
        let scripts_dir = scripts_dir.expect("a write job has a scripts directory");
        let (files, errors) = render_and_write_packs(prepared, chunk, scripts_dir, self.deobfuscate, false);
        (files, errors, Vec::new())
    }

    fn as2(&self, _index: usize, swf: &Swf, _key: &str, target: Option<&Path>) -> (usize, Vec<String>, Vec<AstVisit<()>>) {
        let target = target.expect("a write job has an output target");
        let (files, errors) = Exporter::with_deobfuscate(swf, self.deobfuscate).write_as2_scripts(target);
        (files, errors, Vec::new())
    }
}

/// Selective write: only the AS3 packs the caller's `(key, path)` filter accepts, no AS1/2.
struct FilteredWrite<'a, F> {
    root: &'a Path,
    filter: &'a F,
    deobfuscate: bool,
}

impl<F> BatchJob for FilteredWrite<'_, F>
where
    F: Fn(&str, &str) -> bool + Sync,
{
    type Ast = ();
    const SELECTIVE: bool = true;
    const VISITS: bool = false;

    fn deobfuscate(&self) -> bool {
        self.deobfuscate
    }

    fn root(&self) -> Option<&Path> {
        Some(self.root)
    }

    fn wanted(&self, key: &str, path: &str) -> bool {
        (self.filter)(key, path)
    }

    fn whole(&self, _index: usize, loaded: LoadedSwf, key: &str) -> (usize, Vec<String>, Vec<AstVisit<()>>) {
        let target = self.root.join(key);
        let filter = self.filter;
        let exporter = Exporter::with_parsed(&loaded.swf, loaded.abcs, self.deobfuscate);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| exporter.write_scripts_filtered(&target, |path| filter(key, path))));
        match r {
            Ok((files, errors)) => (files, errors, Vec::new()),
            Err(_) => (0, vec![format!("{key}: script selection failed")], Vec::new()),
        }
    }

    fn packs(&self, _index: usize, prepared: &Prepared, chunk: &[PackPlan], _key: &str, scripts_dir: Option<&Path>) -> (usize, Vec<String>, Vec<(usize, AstVisit<()>)>) {
        let scripts_dir = scripts_dir.expect("a write job has a scripts directory");
        let (files, errors) = render_and_write_packs(prepared, chunk, scripts_dir, self.deobfuscate, true);
        (files, errors, Vec::new())
    }

    fn as2(&self, _index: usize, _swf: &Swf, _key: &str, _target: Option<&Path>) -> (usize, Vec<String>, Vec<AstVisit<()>>) {
        // Selective mode keeps no AS1/2 SWF to write; this is unreachable.
        (0, Vec::new(), Vec::new())
    }
}

/// AST visit mode: no output root, no directories, and no source text.
struct VisitJob<'a, V, R> {
    visitor: &'a V,
    deobfuscate: bool,
    value: PhantomData<fn() -> R>,
}

impl<V, R> BatchJob for VisitJob<'_, V, R>
where
    V: Fn(&str, &str, ScriptAst<'_>) -> R + Sync,
    R: Send,
{
    type Ast = R;
    const SELECTIVE: bool = false;
    const VISITS: bool = true;

    fn deobfuscate(&self) -> bool {
        self.deobfuscate
    }

    fn whole(&self, _index: usize, loaded: LoadedSwf, key: &str) -> (usize, Vec<String>, Vec<AstVisit<R>>) {
        let exporter = Exporter::with_parsed(&loaded.swf, loaded.abcs, self.deobfuscate);
        let (visits, errors) = exporter.visit_script_asts(|path, ast| (self.visitor)(key, path, ast));
        (0, errors, visits)
    }

    fn packs(&self, _index: usize, prepared: &Prepared, chunk: &[PackPlan], key: &str, _scripts_dir: Option<&Path>) -> (usize, Vec<String>, Vec<(usize, AstVisit<R>)>) {
        let visitor = |path: &str, ast: ScriptAst<'_>| (self.visitor)(key, path, ast);
        let (visits, errors) = visit_packs(prepared, chunk, &visitor, self.deobfuscate);
        (0, errors, visits)
    }

    fn as2(&self, _index: usize, swf: &Swf, key: &str, _target: Option<&Path>) -> (usize, Vec<String>, Vec<AstVisit<R>>) {
        let exporter = Exporter::with_deobfuscate(swf, self.deobfuscate);
        let visitor = |path: &str, ast: ScriptAst<'_>| (self.visitor)(key, path, ast);
        let (visits, errors) = exporter.visit_as2_scripts(&visitor);
        (0, errors, visits)
    }
}

/// What the prescan keeps of one SWF: its weights. The parsed SWF is dropped at once, so the
/// prescan holds at most one SWF per worker.
struct ScannedMeta {
    method_bodies: usize,
    bytecode_bytes: u64,
}

impl ScannedMeta {
    /// The export weight of an unsharded SWF.
    fn weight(&self) -> u64 {
        self.method_bodies as u64 + self.bytecode_bytes
    }
}

enum Prescan {
    Ok(ScannedMeta),
    Failed(String, Duration),
}

/// Converts a panic from one input phase to an error before taking any scheduling locks.
fn guard_phase<T>(input: &Path, phase: &'static str, f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(|| {
        #[cfg(test)]
        shard_tests::panic_if_armed(input, phase);
        f()
    }))
    .map_err(|payload| {
        let message = payload.downcast_ref::<String>().map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("<non-string panic payload>");
        format!("{}: {phase} panicked: {message}", input.display())
    })
}

/// One SWF read, parsed and weighted, owned by the worker that exports it.
struct LoadedSwf {
    swf: Swf,
    abcs: Vec<(Vec<usize>, Abc)>,
    method_bodies: usize,
    bytecode_bytes: u64,
    /// The inspection plan an instrumented load produced (`None` on the plain load).
    inspection: Option<InputPlan>,
    /// The plan's type index, carried by value from the load into the prepared owner or the
    /// serial execution; it lives exactly as long as the input's work, never in artifacts.
    index: Option<Arc<crate::abc::decomp::index::AbcIndex>>,
    /// Per parsed ABC: the inventory's absence-trust decision, read before the parsed ABCs
    /// move into the execution.
    abc_trust: Vec<bool>,
    /// Precomputed per-ABC context seeds carried from inspection planning.
    ctx_seeds: Vec<Option<super::inspection::AbcCtxSeed>>,
}

/// Reads and parses one SWF with its ABC tags; the file bytes are released before the ABC
/// decode. Every read and parse is counted into the phase's accumulator.
fn load_swf(path: &Path, rounds: &RoundsAcc) -> Result<LoadedSwf, String> {
    rounds.read();
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    rounds.swf();
    let swf = Swf::parse(&data).map_err(|e| format!("{}: {e}", path.display()))?;
    drop(data);
    // The single walk serves both the tags and the count: every tag that reached `Abc::parse`
    // (the lenient `tag_abc` gate) was an attempt, its payload failure included.
    let (abcs, attempts) = parse_abc_tags_counted(&swf);
    rounds.abc(attempts);
    let (method_bodies, bytecode_bytes) = abcs
        .iter()
        .fold((0usize, 0u64), |(n, b), (_, a)| (n + a.bodies.len(), b + a.bodies.iter().map(|body| body.code.len() as u64).sum::<u64>()));
    Ok(LoadedSwf { swf, abcs, method_bodies, bytecode_bytes, inspection: None, index: None, abc_trust: Vec::new(), ctx_seeds: Vec::new() })
}

/// The immutable per-SWF state the pack shards share: parsed once, indexed once, read-only
/// afterwards. The element positions of `abcs` are stable from the index build on, so every
/// shard can rely on the addresses behind the index.
struct Prepared {
    abcs: Vec<(Vec<usize>, Abc)>,
    index: Arc<crate::abc::decomp::index::AbcIndex>,
    swf_ctx: SwfContext,
    embeds: HashMap<String, Vec<String>>,
    /// Per ABC: the context pieces that do not depend on rendering order.
    ctxs: Vec<ShardCtx>,
    /// Per parsed ABC: the inventory's absence-trust decision, read before the parsed ABCs
    /// moved into the prepared owner. The shard path's `inspect_pack_with` flag.
    abc_trust: Vec<bool>,
}

/// A planned sharded SWF: the shared owner, every pack in serial abc → script → pack order
/// with its final path, and the SWF itself when it still has AS1/2 scripts to write. The
/// inspection job's plan rides through unchanged, so its decision is never re-made.
struct PreparedPlan {
    prepared: Arc<Prepared>,
    packs: Vec<PackPlan>,
    as2_swf: Option<Swf>,
    method_bodies: usize,
    bytecode_bytes: u64,
    inspection: Option<InputPlan>,
}

/// The context pieces of one ABC that are identical for every shard.
struct ShardCtx {
    custom_ns: HashMap<String, Dotted>,
    display_ns: HashSet<usize>,
}

/// One planned pack: where it renders to and how much work it is.
#[derive(Debug, Clone)]
struct PackPlan {
    /// Position in the SWF's serial pack order.
    order: usize,
    abc: usize,
    script: usize,
    /// The pack's index within its script's pack list (as `PackId` carries).
    pack: usize,
    traits: Vec<usize>,
    is_simple: bool,
    /// Final relative path under `<key>/scripts/`, deduped in serial order.
    path: String,
    weight: u64,
}

/// One micro-batch of packs of an admitted heavy SWF.
struct PackTask {
    index: usize,
    prepared: Arc<Prepared>,
    chunk: Vec<PackPlan>,
    weight: u64,
    chunk_idx: usize,
}

impl PartialEq for PackTask {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for PackTask {}

impl PartialOrd for PackTask {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PackTask {
    /// Heaviest first; equal weights keep the input and chunk order.
    fn cmp(&self, other: &Self) -> Ordering {
        self.weight.cmp(&other.weight).then(Reverse(self.index).cmp(&Reverse(other.index))).then(Reverse(self.chunk_idx).cmp(&Reverse(other.chunk_idx)))
    }
}

/// The progress of one admitted heavy SWF, kept until its last micro-batch finishes. Rendered
/// text is never kept: every pack is on disk when its task ends.
struct ShardState {
    remaining: usize,
    files: usize,
    errors: Vec<String>,
    /// The first panic of a shard or of the AS1/2 write, reported instead of the outcome.
    failed: Option<String>,
    /// Set only when the SWF has AS1/2 scripts; written by the task that finishes last.
    as2_swf: Option<Swf>,
    method_bodies: usize,
    bytecode_bytes: u64,
    /// The bytecode bytes added to the admission budget, returned on completion.
    admitted_bytes: u64,
}

/// The AST-visit counterpart of [`ShardState`]: pack results by serial order, plus the AS1/2
/// tail visited by the task that finishes last. Only allocated in visitor mode.
struct AstShard<A> {
    remaining: usize,
    errors: Vec<String>,
    /// The first panic of a shard or of the AS1/2 tail, reported instead of the outcome.
    failed: Option<String>,
    /// One slot per pack of the SWF's serial plan; every task fills its own packs' slots.
    pack_visits: Vec<Option<AstVisit<A>>>,
    as2_swf: Option<Swf>,
    method_bodies: usize,
    bytecode_bytes: u64,
    admitted_bytes: u64,
}

/// The shared queues and admission budget of the worker loop.
struct SchedState {
    /// (input index, prescanned bytecode bytes), heaviest first.
    pending_heavy: VecDeque<(usize, u64)>,
    /// Input indexes of the unsharded SWFs, heaviest first.
    pending_whole: VecDeque<usize>,
    ready_packs: BinaryHeap<PackTask>,
    active_heavy: usize,
    active_heavy_bytes: u64,
    /// Admitted heavy SWFs whose pack tasks are not queued yet.
    preparing: usize,
    /// A worker panicked: every other worker stops taking work.
    aborted: bool,
}

struct Sched {
    state: Mutex<SchedState>,
    cvar: Condvar,
}

enum Work {
    /// Load, plan and queue the packs of an admitted heavy SWF (index, admitted bytes).
    PrepareHeavy(usize, u64),
    Packs(PackTask),
    Whole(usize),
}

/// Takes the next unit of work, blocking while only a not-yet-admissible heavy SWF is left.
/// A heavy SWF is admitted while fewer than `max_active_heavy` are in flight and their
/// bytecode stays under the budget (one is always admitted); then packs of admitted SWFs
/// run heaviest first, and whole SWFs fill the remaining gaps.
fn pop_work(sched: &Sched, max_active_heavy: usize) -> Option<Work> {
    let mut s = sched.state.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if s.aborted {
            return None;
        }
        if let Some(&(i, bytes)) = s.pending_heavy.front() {
            if s.active_heavy < max_active_heavy && (s.active_heavy == 0 || s.active_heavy_bytes + bytes <= MAX_ACTIVE_HEAVY_BYTECODE_BYTES) {
                s.pending_heavy.pop_front();
                s.active_heavy += 1;
                s.active_heavy_bytes += bytes;
                s.preparing += 1;
                return Some(Work::PrepareHeavy(i, bytes));
            }
        }
        if let Some(task) = s.ready_packs.pop() {
            return Some(Work::Packs(task));
        }
        if let Some(i) = s.pending_whole.pop_front() {
            return Some(Work::Whole(i));
        }
        if s.pending_heavy.is_empty() && s.preparing == 0 {
            return None;
        }
        s = sched.cvar.wait(s).unwrap_or_else(PoisonError::into_inner);
    }
}

/// Holds the admission of a heavy SWF while it loads and plans; releases it again unless the
/// packs were queued (`commit`), also when loading or planning panics.
struct PrepareGuard<'a> {
    sched: &'a Sched,
    bytes: u64,
    committed: bool,
}

impl PrepareGuard<'_> {
    /// Queues the packs; the admission now lasts until the SWF's last task finishes.
    fn commit(&mut self, tasks: Vec<PackTask>) {
        let mut s = self.sched.state.lock().unwrap_or_else(PoisonError::into_inner);
        s.ready_packs.extend(tasks);
        s.preparing -= 1;
        self.committed = true;
        drop(s);
        self.sched.cvar.notify_all();
    }
}

impl Drop for PrepareGuard<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        release_heavy(self.sched, self.bytes, true);
    }
}

/// Returns a heavy SWF's admission (and its `preparing` mark when it never reached the queue)
/// and wakes the waiting workers.
fn release_heavy(sched: &Sched, bytes: u64, was_preparing: bool) {
    let mut s = sched.state.lock().unwrap_or_else(PoisonError::into_inner);
    s.active_heavy -= 1;
    s.active_heavy_bytes -= bytes;
    if was_preparing {
        s.preparing -= 1;
    }
    drop(s);
    sched.cvar.notify_all();
}

/// Stops the whole worker loop when the work unit it guards panics, so no worker sleeps
/// forever on a SWF that will never finish.
struct AbortOnPanic<'a>(&'a Sched);

impl Drop for AbortOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.state.lock().unwrap_or_else(PoisonError::into_inner).aborted = true;
            self.0.cvar.notify_all();
        }
    }
}

/// Exports the scripts of every input into `output_root/<key>/scripts/...` on the pool's
/// large-stack workers.
///
/// The prescan reads and parses each SWF in parallel, keeps only its weights and drops the
/// parsed data. SWFs with more than [`PACK_SHARD_MIN_BODIES`] method bodies are loaded again
/// by an admitted worker, planned once (index, pack list, serial paths) and sharded into pack
/// micro-batches that share the prepared owner; at most a few such SWFs are in flight, bounded
/// by count and by raw bytecode. Everything else exports as a whole through the serial path.
/// Every pack goes to disk as soon as it is rendered. Per-SWF failures do not stop the batch:
/// they are collected in `results`, and the caller decides the exit code.
///
/// A one-worker pool skips all of that and runs one ordered streaming pass instead: each input
/// is loaded once and exported whole on the pool worker, so `prescan` is zero and `export`
/// and `wall` include the per-input load.
pub fn batch(pool: &BigStackPool, inputs: &[BatchInput], output_root: &Path, deobfuscate: bool) -> BatchStats {
    run_batch(pool, inputs, deobfuscate, &FullWrite { root: output_root, deobfuscate }).0
}

/// Exports only the AS3 script packs selected by `filter(key, path)` into
/// `output_root/<key>/scripts/...`.
///
/// `key` is the input's [`BatchInput::key`]; `path` is the pack's final `.as` path relative to
/// that input's scripts folder, with collision suffixes already resolved over the SWF's whole
/// serial pack sequence, so a selected pack keeps the path it has in a full export. Unselected
/// packs are never converted and their directories are not created; no AS1/2 script is
/// exported at all.
///
/// A selective input whose printed identifiers the Stage 1 check cannot establish as
/// order-independent fails before filtering or writing; its `BatchOutcome::errors` carries the
/// same conservative `AS3 selective export requires order-independent identifiers (ABC n)`
/// error as the direct exporter, with zero files.
///
/// Runs on the same scheduler and worker admission as [`batch`]. The filter may be called
/// concurrently for different inputs, always on a working thread, and must be `Sync`; every
/// path of the SWF's serial plan is offered once, and it is never called after that input's
/// result is recorded. Decompiler and filter panics are isolated per pack or whole SWF and
/// reported as errors on that input, so one bad input does not abort the batch.
pub fn batch_filtered(pool: &BigStackPool, inputs: &[BatchInput], output_root: &Path, deobfuscate: bool, filter: impl Fn(&str, &str) -> bool + Sync) -> BatchStats {
    run_batch(pool, inputs, deobfuscate, &FilteredWrite { root: output_root, filter: &filter, deobfuscate }).0
}

/// Visits each exported script's AST without building source text or writing anything.
///
/// Uses the same scheduler and worker admission as [`batch`]. `visitor(key, path, ast)` runs
/// synchronously on the decompiling worker; its invocation order is unspecified when the input
/// is sharded. `path` is the script's `.as` path relative to the scripts folder. The visitor
/// must be `Sync`: its calls may run concurrently for different inputs and, for a sharded SWF,
/// for different pack micro-batches. The returned visits are in serial AS3 pack order followed
/// by the AS1/2 tail. The borrowed [`ScriptAst`] must not be kept past the call.
///
/// A panic in a pack or action visitor is caught and reported as an error for that path; the
/// remaining scripts of that input and all other inputs still run, and `BatchOutcome::files`
/// is always 0. Per-input errors keep [`BatchOutcome`]'s sorted order. A load failure leaves
/// that input's visit list empty.
pub fn batch_visit_asts<R: Send>(pool: &BigStackPool, inputs: &[BatchInput], deobfuscate: bool, visitor: impl Fn(&str, &str, ScriptAst<'_>) -> R + Sync) -> BatchAstStats<R> {
    let job = VisitJob { visitor: &visitor, deobfuscate, value: PhantomData };
    let (batch, visits) = run_batch(pool, inputs, deobfuscate, &job);
    BatchAstStats { batch, visits: visits.unwrap_or_else(|| (0..inputs.len()).map(|_| Vec::new()).collect()) }
}

/// The inspection job: the scheduler's write-free visit mode over a planned selection. The
/// load decodes through the raw inventory (the scheduled round's single ABC parse carries the
/// evidence notes) and runs the plan phase there; the executions append their statuses,
/// diagnostics and counts to the input's report artifacts.
struct InspectJob<'a, P, I, R> {
    plan: &'a P,
    inspect: &'a I,
    deobfuscate: bool,
    /// Per input, in input order: the report artifacts assembled during the run. The slot is
    /// stashed before the selector runs, so a panicking plan still yields a partial report.
    artifacts: Mutex<Vec<Option<InputArtifacts>>>,
    /// Per input, in input order: the executed visits as `(plan order, visit)` pairs, appended
    /// by `whole` and by every pack micro-batch. The scheduler's slot stream carries no plan
    /// orders, so the final assembly reads this sidecar to keep the packs' serial orders.
    visits: Mutex<Vec<Vec<(usize, AstVisit<R>)>>>,
    value: PhantomData<fn() -> R>,
}

impl<P, I, R> BatchJob for InspectJob<'_, P, I, R>
where
    P: Fn(&InputView<'_>) -> Selection + Sync,
    I: for<'a> Fn(PackView<'a>, PackAst<'a>) -> R + Sync,
    R: Send,
{
    type Ast = R;
    const SELECTIVE: bool = true;
    const VISITS: bool = true;

    fn deobfuscate(&self) -> bool {
        self.deobfuscate
    }

    fn load(&self, path: &Path, index: usize, key: &str, rounds: &RoundsAcc) -> Result<LoadedSwf, String> {
        rounds.read();
        let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        rounds.swf();
        let swf = Swf::parse(&data).map_err(|e| format!("{}: {e}", path.display()))?;
        drop(data);
        // The scheduled round's single ABC decode, through the raw inventory: its parse with
        // evidence notes serves both the plan and the execution.
        let mut inv = InputView::with_input_id(InputId(index as u32), key, &swf);
        // The count is the decode's attempts: a tag with raw ABC bytes present (the strict
        // header gate) was a parse call, its payload failure included. `abc().is_some()` would
        // undercount by dropping failed payloads.
        let abc_parses = inv.abcs().filter(|v| v.raw_abc().is_some()).count();
        rounds.abc(abc_parses);
        let input_rounds = Rounds { input_reads: 1, swf_parses: 1, abc_parses: abc_parses as u64 };
        let input_id = inv.identity().id;
        // Plan once: the caller's selection first (it decides how far path resolution may
        // reach), then paths and the safety proof. The artifacts are stashed before the
        // selector runs, so a panicking plan leaves a partial report.
        let mut plan_panicked = false;
        let mut diags: Vec<super::inspection::Diagnostic> = Vec::new();
        // Plan first (one SerialPack per manifest pack, no conversion), then hand the
        // finalized view to the caller's selector exactly once.
        let (serial, index_arc, ctx_seeds, prep_msgs) = plan_serial(&mut inv, self.deobfuscate);
        let selection = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.plan)(&inv))) {
            Ok(sel) => sel,
            Err(payload) => {
                plan_panicked = true;
                diags.push(super::inspection::Diagnostic::new(
                    super::inspection::Stage::Input,
                    super::inspection::DiagnosticKind::PlanPanicked,
                    super::inspection::Location::input(input_id),
                    plan_panic_message(&payload),
                ).with_phase(super::inspection::DiagnosticPhase::Plan));
                Selection::None
            }
        };
        for msg in prep_msgs {
            diags.push(super::inspection::Diagnostic::new(
                super::inspection::Stage::Input,
                super::inspection::DiagnosticKind::PlanPreparation,
                super::inspection::Location::input(input_id),
                msg,
            )
            .with_phase(super::inspection::DiagnosticPhase::Plan));
        }
        let shell = raw::input_report(&inv);
        // The internal plan itself can abort (an index-build panic in `plan_serial` returns an
        // empty plan with a preparation message): the plan is incomplete only when it does not
        // cover the shell's manifest — a prep message alone may be a legitimate path
        // uncertainty, never an abort mark. The same aborted flag drives `run_ok` at the
        // assembly, so packs the plan never reached stay Pending, not deliberately skipped.
        let plan_panicked = plan_panicked || serial.packs.len() != shell.packs.len();
        let (matched, invalid) = match_plan(&serial, input_id, &selection);
        let selection_incomplete = !invalid.is_empty()
            || (matches!(selection, Selection::All) && shell.inventory_coverage != Coverage::Complete);
        // The unmatched-id findings are the plan phase's own (the selection matching ran
        // there), so they carry the same phase as the preparation diagnostics.
        diags.extend(invalid.into_iter().map(|d| d.with_phase(super::inspection::DiagnosticPhase::Plan)));
        let plan = InputPlan { input_id, serial, matched };
        // The plan is stashed as owned data only: the type index stays a local Arc for this
        // load and rides into `prepared` by value — the artifacts never pin one per input.
        self.artifacts.lock().unwrap_or_else(PoisonError::into_inner)[index] = Some(InputArtifacts {
            plan: plan.clone(),
            shell,
            rounds: input_rounds,
            plan_panicked,
            selection_incomplete,
            failed: Vec::new(),
            failed_coverage: Vec::new(),
            visit_coverage: Vec::new(),
            unknown: Vec::new(),
            diags,
            counts: ObservedCounts::default(),
        });
        // The trust table indexes parsed ABCs only (the same numbering the execution's
        // `abcs` uses), so a tag whose payload did not parse is skipped, not trusted.
        let abc_trust: Vec<bool> = inv.abcs().filter(|v| v.abc().is_some()).map(|v| v.absence_trustworthy()).collect();
        let (abcs, _) = inv.into_parsed_abc_tags();
        let (method_bodies, bytecode_bytes) = abcs
            .iter()
            .fold((0usize, 0u64), |(n, b), (_, a)| (n + a.bodies.len(), b + a.bodies.iter().map(|body| body.code.len() as u64).sum::<u64>()));
        Ok(LoadedSwf { swf, abcs, method_bodies, bytecode_bytes, inspection: Some(plan), index: Some(index_arc), abc_trust, ctx_seeds })
    }

    /// The heavy path never re-plans: the load's plan is the decision. An ABC the safety
    /// proof does not clear sends the whole SWF through the serial driver via `Err` — but
    /// only when a selected pack actually lives in such an ABC: an unproven ABC the plan
    /// never touches has no shared-state concern, so the rest still shards.
    fn prepared(&self, loaded: LoadedSwf) -> Result<PreparedPlan, LoadedSwf> {
        let LoadedSwf { swf, abcs, method_bodies, bytecode_bytes, inspection, index, abc_trust, mut ctx_seeds } = loaded;
        let Some(plan) = inspection else { return Err(LoadedSwf { swf, abcs, method_bodies, bytecode_bytes, inspection: None, index, abc_trust, ctx_seeds }) };
        if plan.matched.is_empty() {
            return Ok(PreparedPlan {
                prepared: Arc::new(Prepared {
                    abcs,
                    index: index.unwrap_or_default(),
                    swf_ctx: SwfContext::default(),
                    embeds: HashMap::new(),
                    ctxs: Vec::new(),
                    abc_trust,
                }),
                packs: Vec::new(),
                as2_swf: None,
                method_bodies,
                bytecode_bytes,
                inspection: Some(plan),
            });
        }
        // Shard preparation computes names only for parsed ABCs with matched packs. Serial
        // execution only builds contexts for enumerated groups and can skip a blocked ABC.
        let needs_serial = plan.serial.first_blocked_abc.is_some()
            || plan.serial.packs.iter().any(|p| {
                plan.matched.contains(&(p.abc, p.script, p.pack))
                    && (!plan.serial.skippable[p.group] || p.path.is_none())
            });
        if needs_serial {
            return Err(LoadedSwf { swf, abcs, method_bodies, bytecode_bytes, inspection: Some(plan), index, abc_trust, ctx_seeds });
        }
        let index = index.expect("the inspection load always produces an index");
        let swf_ctx = SwfContext::of(&swf);
        let embeds = Exporter::new(&swf).as3_embeds(false);
        let mut matched_abcs = vec![false; abcs.len()];
        for &(ai, _, _) in &plan.matched {
            if ai < matched_abcs.len() {
                matched_abcs[ai] = true;
            }
        }
        let mut ctxs = Vec::with_capacity(abcs.len());
        for (ai, (_, abc)) in abcs.iter().enumerate() {
            if !matched_abcs[ai] {
                ctxs.push(ShardCtx { custom_ns: HashMap::new(), display_ns: HashSet::new() });
            } else if let Some((custom_ns, display_ns)) = ctx_seeds.get_mut(ai).and_then(Option::take) {
                ctxs.push(ShardCtx {
                    custom_ns,
                    display_ns: display_ns.unwrap_or_else(|| crate::abc::usages::colliding_multinames(abc)),
                });
            } else {
                ctxs.push(ShardCtx { custom_ns: index.custom_namespaces(abc), display_ns: crate::abc::usages::colliding_multinames(abc) });
            }
        }
        // Every planned pack joins the shard plan — a selected pack whose path planning left
        // unproven above already sent the SWF to the serial path, so the remaining ones all
        // have established paths. The selected unknowns are never filtered from execution;
        // the report assembly reads the real paths from the plan (`None` shows as such),
        // while this shard plan's path strings are internal-only (the scheduler's chunking
        // and error text never reach the report).
        let packs = plan
            .serial
            .packs
            .iter()
            .map(|p| PackPlan { order: p.order, abc: p.abc, script: p.script, pack: p.pack, traits: p.traits.clone(), is_simple: p.is_simple, path: p.path.clone().unwrap_or_default(), weight: p.weight })
            .collect();
        Ok(PreparedPlan { prepared: Arc::new(Prepared { abcs, index, swf_ctx, embeds, ctxs, abc_trust }), packs, as2_swf: None, method_bodies, bytecode_bytes, inspection: Some(plan) })
    }

    /// Maps the load's selection onto the scheduler's pack plan; the decision is never
    /// re-made, only matched pack for pack.
    fn plan(&self, _index: usize, _key: &str, packs: &[PackPlan], plan: Option<&InputPlan>) -> (Vec<bool>, Vec<String>) {
        let Some(plan) = plan else { return (packs.iter().map(|_| false).collect(), vec!["the inspection plan is missing".to_string()]) };
        (packs.iter().map(|p| plan.matched.contains(&(p.abc, p.script, p.pack))).collect(), Vec::new())
    }

    /// Whole-SWF serial path: the load's plan and parse serve the serial driver directly.
    fn whole(&self, index: usize, loaded: LoadedSwf, key: &str) -> (usize, Vec<String>, Vec<AstVisit<R>>) {
        let LoadedSwf { swf, abcs, method_bodies: _, bytecode_bytes: _, inspection, index: index_arc, abc_trust, mut ctx_seeds } = loaded;
        let Some(mut plan) = inspection else { return (0, vec![format!("{key}: the inspection plan is missing")], Vec::new()) };
        let missing_index = index_arc.is_none();
        let outcome = match index_arc {
            Some(index_arc) => execute_serial(&swf, abcs, &mut plan.serial, &index_arc, &plan.matched, self.deobfuscate, &abc_trust, &mut ctx_seeds, self.inspect, plan.input_id),
            None => {
                // The load planned but the index was not carried (defensive): rebuild once
                // here rather than fail the input.
                let index = crate::abc::decomp::index_for(&abcs.iter().map(|(_, a)| a).collect::<Vec<_>>());
                execute_serial(&swf, abcs, &mut plan.serial, &index, &plan.matched, self.deobfuscate, &abc_trust, &mut ctx_seeds, self.inspect, plan.input_id)
            }
        };
        let errors = outcome.failed.iter().map(|(o, _)| format!("{}: decompilation error", plan.serial.packs[*o].path.as_deref().unwrap_or("<unknown>"))).collect();
        {
            let mut artifacts = self.artifacts.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(a) = artifacts[index].as_mut() {
                if missing_index {
                    a.diags.push(super::inspection::Diagnostic::new(
                        super::inspection::Stage::Input,
                        super::inspection::DiagnosticKind::PlanPreparation,
                        super::inspection::Location::input(plan.input_id),
                        "the plan's type index was not carried; it was rebuilt for execution",
                    )
                    .with_phase(super::inspection::DiagnosticPhase::Plan));
                }
                a.failed.extend(outcome.failed);
                a.failed_coverage.extend(outcome.failed_coverage);
                a.visit_coverage.extend(outcome.visit_coverage);
                a.unknown.extend(outcome.unknown);
                a.diags.extend(outcome.diags);
                a.counts.merge(outcome.counts);
                // The serial fallback refined the plan's path-unproven packs in place; the
                // artifacts keep the authoritative paths the report is assembled from.
                a.plan = plan.clone();
            }
        }
        // The whole-SWF visits keep their serial plan orders in the sidecar; the scheduler's
        // own visit slots would lose them (it enumerates the list from 0).
        self.visits.lock().unwrap_or_else(PoisonError::into_inner)[index].extend(outcome.visits);
        (0, errors, Vec::new())
    }

    /// One pack micro-batch: pack views rebuilt over the shared prepared state and this
    /// input's plan records (read through the artifacts by reference; no plan is cloned),
    /// one context per ABC involved.
    fn packs(&self, index: usize, prepared: &Prepared, chunk: &[PackPlan], key: &str, _scripts_dir: Option<&Path>) -> (usize, Vec<String>, Vec<(usize, AstVisit<R>)>) {
        let (input_id, records): (InputId, Vec<Option<SerialPack>>) = {
            let artifacts = self.artifacts.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(a) = artifacts[index].as_ref() else { return (0, vec![format!("{key}: the inspection plan is missing")], Vec::new()) };
            // The plan's records are exactly indexed by their serial order, so the chunk's
            // records are direct `get(order)` lookups; only this chunk's (at most
            // `PACKS_PER_MICRO_BATCH` small records) are cloned, never the whole plan.
            let records = chunk.iter().map(|p| a.plan.serial.packs.get(p.order).cloned()).collect();
            (a.plan.input_id, records)
        };
        let mut ctxs: HashMap<usize, Ctx<'_>> = HashMap::new();
        let (mut visits, mut failed, mut failed_coverage, mut visit_coverage, mut diags) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut counts = ObservedCounts::default();
        for (p, rec) in chunk.iter().zip(&records) {
            let Some(sp) = rec else {
                // The plan's serial record is missing (defensive; the two plans are built
                // from the same enumeration). Fail closed for this pack.
                failed.push((p.order, PackExecKind::ConversionFailed));
                failed_coverage.push((p.order, Coverage::Unknown));
                diags.push(failed_diag(input_id, &[], 0, p.script, p.pack, &p.path, PackExecKind::ConversionFailed));
                continue;
            };
            let ctx = ctxs.entry(p.abc).or_insert_with(|| pack_ctx(&prepared.abcs[p.abc].1, &prepared.ctxs[p.abc], &prepared.index, &prepared.swf_ctx, &prepared.embeds, self.deobfuscate));
            let abc = &prepared.abcs[p.abc].1;
            let pack = Pack { script: p.script, traits: p.traits.clone(), is_simple: p.is_simple };
            // The shard path shares the serial path's availability rule (see
            // `super::inspection::ast_usable`): the callback sees a healthy empty AST only
            // when the tag's evidence is trustworthy.
            let absence_trust = prepared.abc_trust.get(p.abc).copied().unwrap_or(false);
            // The callback's verdict, collapsed to one Result: `Ok` is a recorded visit with
            // its coverage, `Err` carries (how it failed, how far the pass got). The initial
            // value is fail-closed for the impossible case of the callback never running.
            let mut result: Result<(AstVisit<R>, Coverage), (PackExecKind, Coverage)> = Err((PackExecKind::ConversionFailed, Coverage::Unknown));
            let seen = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                script::inspect_pack_with(ctx, &pack, absence_trust, |ast| {
                    counts.add(ast.conversion_counts());
                    let cov = ast_coverage(&ast);
                    ast_diagnostics(input_id, sp, &ast, &mut diags);
                    if !ast_usable(&ast, absence_trust) {
                        result = Err((PackExecKind::ConversionFailed, cov));
                        // A distinct kind from a conversion panic, with the phase the serial
                        // path's same finding carries.
                        diags.push(super::inspection::Diagnostic::new(
                            super::inspection::Stage::Pack,
                            super::inspection::DiagnosticKind::AstUnavailable,
                            super::inspection::Location::pack(input_id, sp.tag_path.clone(), sp.abc_ordinal, p.script, p.pack),
                            format!("{}: the pass produced no usable AST", sp.path.as_deref().unwrap_or("<unknown>")),
                        )
                        .with_phase(super::inspection::DiagnosticPhase::Convert));
                        return;
                    }
                    // The callback runs after the conversion and the null-writer dry print;
                    // a panic in it cannot corrupt the shared state of a proven ABC.
                    let seen = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let view = super::inspection::pack_view_of(input_id, sp, abc, &pack);
                        (self.inspect)(view, ast)
                    }));
                    match seen {
                        Ok(value) => result = Ok((AstVisit { path: sp.path.clone().unwrap_or_default(), value }, cov)),
                        Err(_) => {
                            // The visitor panicked; the AST itself was available, so the
                            // computed coverage rides in the same (kind, Coverage) shape the
                            // report reads — exactly the serial path's handling.
                            result = Err((PackExecKind::VisitorFailed, cov));
                            diags.push(failed_diag(input_id, &sp.tag_path, sp.abc_ordinal, p.script, p.pack, sp.path.as_deref().unwrap_or("<unknown>"), PackExecKind::VisitorFailed).with_phase(super::inspection::DiagnosticPhase::Inspect));
                        }
                    }
                })
            }));
            match seen {
                Ok(()) => match result {
                    Ok((visit, cov)) => {
                        visits.push((p.order, visit));
                        visit_coverage.push((p.order, cov));
                    }
                    // No usable AST, or the visitor panicked: both keep the computed
                    // coverage in the same (kind, Coverage) shape the report reads.
                    Err((kind, cov)) => {
                        failed.push((p.order, kind));
                        failed_coverage.push((p.order, cov));
                    }
                },
                // The conversion panicked before any AST existed: the callback never ran.
                Err(_) => {
                    counts.unmeasured_packs += 1;
                    failed.push((p.order, PackExecKind::ConversionFailed));
                    failed_coverage.push((p.order, Coverage::Partial));
                    diags.push(failed_diag(input_id, &sp.tag_path, sp.abc_ordinal, p.script, p.pack, sp.path.as_deref().unwrap_or("<unknown>"), PackExecKind::ConversionFailed).with_phase(super::inspection::DiagnosticPhase::Convert));
                }
            }
        }
        let errors = failed
            .iter()
            .map(|(o, _)| {
                let path = chunk.iter().find(|p| p.order == *o).map(|p| p.path.as_str());
                format!("{}: decompilation error", path.unwrap_or("<unknown>"))
            })
            .collect();
        {
            let mut artifacts = self.artifacts.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(a) = artifacts[index].as_mut() {
                a.failed.extend(failed);
                a.failed_coverage.extend(failed_coverage);
                a.visit_coverage.extend(visit_coverage);
                a.diags.extend(diags);
                a.counts.merge(counts);
            }
        }
        // The pack visits carry their serial plan orders in the sidecar; the scheduler's own
        // visit slots would drop them (it enumerates the list from 0).
        self.visits.lock().unwrap_or_else(PoisonError::into_inner)[index].extend(visits);
        (0, errors, Vec::new())
    }

    /// AS3 only: the selective path keeps no AS1/2 SWF to visit; this is unreachable.
    fn as2(&self, _index: usize, _swf: &Swf, _key: &str, _target: Option<&Path>) -> (usize, Vec<String>, Vec<AstVisit<R>>) {
        (0, Vec::new(), Vec::new())
    }

    /// A guarded scheduler phase panicked after the load: one typed input-level diagnostic on
    /// the input's artifacts, so the report carries the finding even when the outcome error
    /// does not survive the assembly. The load phase is before this — a failed load stashes
    /// no artifacts, and its error already reaches the caller through the outcome.
    fn panicked(&self, index: usize, phase: &str, message: &str) {
        let mut artifacts = self.artifacts.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(a) = artifacts[index].as_mut() {
            a.diags.push(super::inspection::Diagnostic::new(
                super::inspection::Stage::Input,
                super::inspection::DiagnosticKind::Other,
                super::inspection::Location::input(a.plan.input_id),
                format!("the {phase} phase panicked: {message}"),
            )
            .with_phase(super::inspection::DiagnosticPhase::Convert));
        }
    }
}

/// Runs a planned AS3 inspection over every input of a batch: the same scheduler, worker
/// admission and pack micro-batching as [`batch`], with the scheduled round's single ABC
/// decode going through the raw inventory so the executed ABCs carry the evidence notes.
///
/// The plan phase runs once per input, on the input's own inventory:
/// `plan(&InputView) -> Selection` decides what to inspect — [`Selection::All`] visits every
/// pack, [`Selection::None`] converts nothing, and [`Selection::only`] names packs by their
/// opaque IDs. IDs must match the current input and pass. A mismatched ID yields
/// [`InvalidSelection`](super::inspection::DiagnosticKind::InvalidSelection) on the input's
/// report. Duplicate matching IDs select a pack once.
///
/// `inspect(view, ast)` runs synchronously on the decompiling worker after a pack's
/// conversion and null-writer dry run, when the pass provides usable AST evidence. A callback
/// panic affects its own pack. If a selected pack needs serial replay, or class references
/// block enumeration of an ABC, inspection executes that SWF serially. Replay may convert
/// and null-render unselected packs to advance the shared naming state. A conversion panic
/// during replay makes the remaining selected packs of the affected ABC unknown.
///
/// Each input gets an [`InputReport`](super::inspection::InputReport) in manifest order.
/// It lists packs in serial export order with optional `.as` paths, status and AST coverage.
/// A failure before inventory construction produces a report with `LoadFailed`.
/// A plan panic retains the inventory with a `PlanPanicked` diagnostic.
/// The batch level
/// folds the two coverages and carries the scheduler's statistics.
pub fn batch_inspect_as3<R, P, I>(pool: &BigStackPool, inputs: &[BatchInput], deobfuscate: bool, plan: P, inspect: I) -> BatchInspectionReport<R>
where
    P: Fn(&InputView<'_>) -> Selection + Sync,
    I: for<'a> Fn(PackView<'a>, PackAst<'a>) -> R + Sync,
    R: Send,
{
    let job = InspectJob {
        plan: &plan,
        inspect: &inspect,
        deobfuscate,
        artifacts: Mutex::new((0..inputs.len()).map(|_| None).collect()),
        visits: Mutex::new((0..inputs.len()).map(|_| Vec::new()).collect()),
        value: PhantomData,
    };
    let (batch, _) = run_batch(pool, inputs, deobfuscate, &job);
    let artifacts = job.artifacts.into_inner().unwrap_or_else(PoisonError::into_inner);
    let mut visit_stream = job.visits.into_inner().unwrap_or_else(PoisonError::into_inner);
    let report_inputs = artifacts
        .into_iter()
        .enumerate()
        .map(|(i, a)| match a {
            None => raw::load_failed(InputId(i as u32), &inputs[i].key, batch.results[i].outcome.as_ref().err().cloned().unwrap_or_else(|| "the input failed before its inventory was built".to_string())),
            Some(a) => {
                // A panicking plan is an aborted run: packs the plan selected but that never
                // reported stay Pending instead of reading as deliberately skipped, and the
                // report reads no paths (the undecided single-input form — empty `paths`
                // keeps every manifest pack listed with `path: None`). The panic diagnostic
                // is already on the artifacts; the assembly adds no second.
                let run_ok = batch.results[i].outcome.is_ok() && !a.plan_panicked;
                let paths = if a.plan_panicked { Vec::new() } else { a.plan.serial.paths() };
                let matched_orders: BTreeSet<usize> = a.plan.serial.packs.iter().filter(|p| a.plan.matched.contains(&(p.abc, p.script, p.pack))).map(|p| p.order).collect();
                let stats = InspectionStats { rounds: a.rounds, conversions: a.counts };
                let visits = std::mem::take(&mut visit_stream[i]);
                finalize_report(a.shell, paths, visits, &a.visit_coverage, &a.failed, &a.failed_coverage, &a.unknown, &matched_orders, run_ok, a.selection_incomplete, Some(stats), a.diags)
            }
        })
        .collect::<Vec<_>>();
    BatchInspectionReport { inventory_coverage: Coverage::fold(report_inputs.iter().map(|r| &r.inventory_coverage)), ast_coverage: Coverage::fold(report_inputs.iter().map(|r| &r.ast_coverage)), inputs: report_inputs, batch: Some(batch) }
}
/// The one scheduler behind [`batch`], [`batch_filtered`] and [`batch_visit_asts`].
///
/// The job's constants select the write or visit branches; both modes share the prescan,
/// LPT order, heavy admission budget and one-worker streaming pass. A write job gets no AST
/// slots and a visitor job constructs no output path.
fn run_batch<J: BatchJob>(pool: &BigStackPool, inputs: &[BatchInput], deobfuscate: bool, job: &J) -> (BatchStats, Option<Vec<Vec<AstVisit<J::Ast>>>>) {
    let _ = deobfuscate;
    let wall = Instant::now();
    let threads = pool.threads();
    if threads == 1 {
        let export_started = Instant::now();
        let execute_rounds = RoundsAcc::default();
        let rounds_ref = &execute_rounds;
        let (results, visits) = pool.install(move || {
            let mut visits: Option<Vec<Vec<AstVisit<J::Ast>>>> = if J::VISITS { Some((0..inputs.len()).map(|_| Vec::new()).collect()) } else { None };
            let results = inputs
                .iter()
                .enumerate()
                .map(|(i, inp)| match load_job_guarded(job, &inp.input, i, &inp.key, rounds_ref) {
                    Ok(loaded) => {
                        let (method_bodies, bytecode_bytes) = (loaded.method_bodies, loaded.bytecode_bytes);
                        match guard_phase(&inp.input, "export", || job.whole(i, loaded, &inp.key)) {
                            Ok((files, errors, found)) => {
                                if let Some(v) = visits.as_mut() {
                                    v[i].extend(found);
                                }
                                BatchItemResult { method_bodies, bytecode_bytes, elapsed: wall.elapsed(), outcome: Ok(BatchOutcome::new(files, errors)) }
                            }
                            Err(e) => {
                                job.panicked(i, "export", &e);
                                BatchItemResult { method_bodies, bytecode_bytes, elapsed: wall.elapsed(), outcome: Err(e) }
                            }
                        }
                    }
                    Err(e) => BatchItemResult { method_bodies: 0, bytecode_bytes: 0, elapsed: wall.elapsed(), outcome: Err(e) },
                })
                .collect::<Vec<_>>();
            (results, visits)
        });
        let export = export_started.elapsed();
        return (BatchStats { prescan: Duration::ZERO, export, wall: wall.elapsed(), results, prescan_rounds: Rounds::default(), execute_rounds: execute_rounds.snapshot() }, visits);
    }
    let prescan_started = Instant::now();
    let prescan_rounds = RoundsAcc::default();

    // The prescan only reads and parses, then drops the SWF: nothing but the weights stays
    // in memory.
    let scanned: Vec<Prescan> = pool.install(|| {
        inputs
            .par_iter()
            .map(|inp| match load_guarded(&inp.input, "prescan", &prescan_rounds) {
                Ok(l) => Prescan::Ok(ScannedMeta { method_bodies: l.method_bodies, bytecode_bytes: l.bytecode_bytes }),
                Err(e) => Prescan::Failed(e, prescan_started.elapsed()),
            })
            .collect()
    });
    let prescan = prescan_started.elapsed();

    let mut results_init: Vec<Option<BatchItemResult>> = (0..inputs.len()).map(|_| None).collect();
    let mut heavy: Vec<(usize, u64, u64)> = Vec::new();
    let mut whole: Vec<(usize, u64)> = Vec::new();
    let mut any_abc = false;
    for (i, item) in scanned.into_iter().enumerate() {
        match item {
            Prescan::Ok(m) => {
                any_abc |= m.method_bodies > 0;
                if m.method_bodies > PACK_SHARD_MIN_BODIES {
                    heavy.push((i, m.weight(), m.bytecode_bytes));
                } else {
                    whole.push((i, m.weight()));
                }
            }
            Prescan::Failed(e, elapsed) => results_init[i] = Some(BatchItemResult { method_bodies: 0, bytecode_bytes: 0, elapsed, outcome: Err(e) }),
        }
    }
    heavy.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    whole.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    // One preheat of the player library index when any input carries ABC tags; SWFs without
    // them never build a SWF-local index.
    if any_abc {
        crate::abc::decomp::index::player_global();
    }

    let max_active_heavy = threads.clamp(1, 12);
    let sched = Sched {
        state: Mutex::new(SchedState {
            pending_heavy: heavy.into_iter().map(|(i, _, bytes)| (i, bytes)).collect(),
            pending_whole: whole.into_iter().map(|(i, _)| i).collect(),
            ready_packs: BinaryHeap::new(),
            active_heavy: 0,
            active_heavy_bytes: 0,
            preparing: 0,
            aborted: false,
        }),
        cvar: Condvar::new(),
    };
    let results = Mutex::new(results_init);
    // Only one half of these bookkeeping sets exists for a given job; the other stays `None`
    // and allocates nothing.
    let merges: Option<Mutex<Vec<Option<ShardState>>>> = if J::VISITS { None } else { Some(Mutex::new((0..inputs.len()).map(|_| None).collect())) };
    let ast_merges: Option<Mutex<Vec<Option<AstShard<J::Ast>>>>> = if J::VISITS { Some(Mutex::new((0..inputs.len()).map(|_| None).collect())) } else { None };
    let ast_slots: Option<AstSlots<J::Ast>> = J::VISITS.then(|| (0..inputs.len()).map(|_| Mutex::new(Vec::new())).collect());
    let record = |i: usize, method_bodies: usize, bytecode_bytes: u64, outcome: Result<BatchOutcome, String>| {
        results.lock().unwrap_or_else(PoisonError::into_inner)[i] = Some(BatchItemResult { method_bodies, bytecode_bytes, elapsed: prescan_started.elapsed(), outcome });
    };

    let export_started = Instant::now();
    let execute_rounds = RoundsAcc::default();
    // Every worker of the pool runs this loop; the locks only guard queue and bookkeeping
    // operations, never a load, a render or a write. The worker that finishes a sharded
    // SWF's last task also writes its AS1/2 scripts and reports it.
    pool.broadcast(|_| {
        while let Some(work) = pop_work(&sched, max_active_heavy) {
            let _abort = AbortOnPanic(&sched);
            match work {
                Work::Whole(i) => match load_job_guarded(job, &inputs[i].input, i, &inputs[i].key, &execute_rounds) {
                    Ok(loaded) => {
                        let (method_bodies, bytecode_bytes) = (loaded.method_bodies, loaded.bytecode_bytes);
                        match guard_phase(&inputs[i].input, "export", || job.whole(i, loaded, &inputs[i].key)) {
                            Ok((files, errors, found)) => {
                                if let Some(slots) = ast_slots.as_ref() {
                                    slots[i].lock().unwrap_or_else(PoisonError::into_inner).extend(found.into_iter().enumerate().map(|(j, visit)| ((0, j), visit)));
                                }
                                record(i, method_bodies, bytecode_bytes, Ok(BatchOutcome::new(files, errors)));
                            }
                            Err(e) => {
                                job.panicked(i, "export", &e);
                                record(i, method_bodies, bytecode_bytes, Err(e));
                            }
                        }
                    }
                    Err(e) => record(i, 0, 0, Err(e)),
                },
                Work::PrepareHeavy(i, admitted) => {
                    // The admission is held only while this worker loads and prepares; every
                    // failure or panic below drops `guard` exactly once unless the packs were
                    // queued, when the shard's last task returns it instead.
                    let mut guard = PrepareGuard { sched: &sched, bytes: admitted, committed: false };
                    let path = &inputs[i].input;
                    let loaded = match load_job_guarded(job, path, i, &inputs[i].key, &execute_rounds) {
                        Ok(loaded) => loaded,
                        Err(e) => {
                            drop(guard);
                            record(i, 0, 0, Err(e));
                            continue;
                        }
                    };
                    let (method_bodies, bytecode_bytes) = (loaded.method_bodies, loaded.bytecode_bytes);
                    // `prepare` covers the index build and the pack weighting, so a panic
                    // anywhere in it is contained and the guard still returns the admission.
                    let plan = match guard_phase(path, "prepare", || job.prepared(loaded)) {
                        Ok(Ok(plan)) => plan,
                        Ok(Err(loaded)) => {
                            // An ABC the safety proof does not clear: serial execution, still
                            // inside the heavy budget.
                            let (method_bodies, bytecode_bytes) = (loaded.method_bodies, loaded.bytecode_bytes);
                            let outcome = guard_phase(path, "export", || job.whole(i, loaded, &inputs[i].key));
                            drop(guard);
                            match outcome {
                                Ok((files, errors, found)) => {
                                    if let Some(slots) = ast_slots.as_ref() {
                                        slots[i].lock().unwrap_or_else(PoisonError::into_inner).extend(found.into_iter().enumerate().map(|(j, visit)| ((0, j), visit)));
                                    }
                                    record(i, method_bodies, bytecode_bytes, Ok(BatchOutcome::new(files, errors)));
                                }
                                Err(e) => {
                                    job.panicked(i, "export", &e);
                                    record(i, method_bodies, bytecode_bytes, Err(e));
                                }
                            }
                            continue;
                        }
                        Err(e) => {
                            drop(guard);
                            job.panicked(i, "prepare", &e);
                            record(i, method_bodies, bytecode_bytes, Err(e));
                            continue;
                        }
                    };
                    let PreparedPlan { prepared, mut packs, as2_swf, method_bodies, bytecode_bytes, inspection } = plan;
                    let target = job.root().map(|root| root.join(&inputs[i].key));
                    // The serial pack count before any selection: a visit job's slots are
                    // indexed by it, whatever the selection keeps.
                    let serial_packs = packs.len();
                    // Resolve every path before the predicate: the retained set is filtered
                    // only after the serial dedupe assigned its final names.
                    let mut plan_errors: Vec<String> = Vec::new();
                    if J::SELECTIVE {
                        let full_plan: Vec<String> = packs.iter().map(|p| p.path.clone()).collect();
                        let planned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.plan(i, &inputs[i].key, &packs, inspection.as_ref())));
                        match planned {
                            Ok((selection, errors)) => {
                                packs = packs.into_iter().enumerate().filter_map(|(j, p)| selection.get(j).copied().unwrap_or(false).then_some(p)).collect();
                                plan_errors = errors;
                            }
                            Err(_) => {
                                drop(prepared);
                                drop(guard);
                                record(i, method_bodies, bytecode_bytes, Ok(BatchOutcome::new(0, vec![format!("{}: script selection failed", inputs[i].key)])));
                                continue;
                            }
                        }
                        // A non-empty selection prepares the selected parents once, before
                        // chunking; the filter already saw the logical paths and the writes
                        // keep using them. Visitor jobs never write.
                        if !packs.is_empty() && job.root().is_some() {
                            let scripts_dir = target.as_ref().expect("a write job has a target").join(Kind::Scripts.dir());
                            let selected_paths: Vec<&str> = packs.iter().map(|p| p.path.as_str()).collect();
                            if let Err(e) = guard_phase(path, "prepare", || prepare_selected_dirs(&scripts_dir, &full_plan, &selected_paths)) {
                                drop(prepared);
                                drop(guard);
                                record(i, method_bodies, bytecode_bytes, Err(e));
                                continue;
                            }
                        }
                    } else if !J::VISITS {
                        if let Err(e) = guard_phase(path, "prepare", || precreate_script_dirs(target.as_ref().expect("a write job has a target"), &packs)) {
                            drop(prepared);
                            drop(guard);
                            record(i, method_bodies, bytecode_bytes, Err(e));
                            continue;
                        }
                    }
                    if packs.is_empty() {
                        drop(prepared);
                        if J::SELECTIVE {
                            // Nothing selected: no directory was created and no AS1/2 script
                            // exists to write. The plan's own diagnostics join the outcome.
                            record(i, method_bodies, bytecode_bytes, Ok(BatchOutcome::new(0, plan_errors)));
                        } else {
                            let as2 = as2_swf.map(|swf| guard_phase(path, "as2", || job.as2(i, &swf, &inputs[i].key, target.as_deref())));
                            match as2 {
                                None => record(i, method_bodies, bytecode_bytes, Ok(BatchOutcome::new(0, Vec::new()))),
                                Some(Ok((files, errors, found))) => {
                                    if let Some(slots) = ast_slots.as_ref() {
                                        slots[i].lock().unwrap_or_else(PoisonError::into_inner).extend(found.into_iter().enumerate().map(|(j, visit)| ((usize::MAX, j), visit)));
                                    }
                                    record(i, method_bodies, bytecode_bytes, Ok(BatchOutcome::new(files, errors)));
                                }
                                Some(Err(e)) => record(i, method_bodies, bytecode_bytes, Err(e)),
                            }
                        }
                    } else {
                        packs.sort_by(|a, b| b.weight.cmp(&a.weight).then(a.order.cmp(&b.order)));
                        let mut tasks: Vec<PackTask> = Vec::with_capacity(packs.len().div_ceil(PACKS_PER_MICRO_BATCH));
                        let mut rest = packs.into_iter();
                        loop {
                            let chunk: Vec<PackPlan> = rest.by_ref().take(PACKS_PER_MICRO_BATCH).collect();
                            if chunk.is_empty() {
                                break;
                            }
                            let weight = chunk.iter().map(|p| p.weight).sum();
                            tasks.push(PackTask { index: i, prepared: prepared.clone(), chunk, weight, chunk_idx: tasks.len() });
                        }
                        drop(prepared);
                        let task_count = tasks.len();
                        if J::VISITS {
                            let pack_visits = (0..serial_packs).map(|_| None).collect();
                            ast_merges.as_ref().expect("an AST batch has shard state").lock().unwrap_or_else(PoisonError::into_inner)[i] =
                                Some(AstShard { remaining: task_count, errors: plan_errors, failed: None, pack_visits, as2_swf, method_bodies, bytecode_bytes, admitted_bytes: admitted });
                        } else {
                            merges.as_ref().expect("a write batch has shard state").lock().unwrap_or_else(PoisonError::into_inner)[i] =
                                Some(ShardState { remaining: task_count, files: 0, errors: plan_errors, failed: None, as2_swf, method_bodies, bytecode_bytes, admitted_bytes: admitted });
                        }
                        guard.commit(tasks);
                    }
                }
                Work::Packs(task) => {
                    let PackTask { index, prepared, chunk, .. } = task;
                    if J::VISITS {
                        let packed = guard_phase(&inputs[index].input, "packs", || job.packs(index, &prepared, &chunk, &inputs[index].key, None));
                        // The shared owner is released before the SWF can count as finished, and
                        // so before its admission is returned.
                        drop(chunk);
                        drop(prepared);
                        let done = {
                            let mut guard = ast_merges.as_ref().expect("an AST batch has shard state").lock().unwrap_or_else(PoisonError::into_inner);
                            let st = guard[index].as_mut().expect("AST shard state");
                            match packed {
                                Ok((_, errors, found)) => {
                                    for (order, visit) in found {
                                        st.pack_visits[order] = Some(visit);
                                    }
                                    st.errors.extend(errors);
                                }
                                Err(e) => {
                                    job.panicked(index, "packs", &e);
                                    st.failed.get_or_insert(e);
                                }
                            }
                            st.remaining -= 1;
                            if st.remaining == 0 {
                                guard[index].take()
                            } else {
                                None
                            }
                        };
                        let Some(mut st) = done else { continue };
                        let mut visits: Vec<(AstKey, AstVisit<J::Ast>)> = st.pack_visits.into_iter().enumerate().filter_map(|(order, visit)| visit.map(|v| ((order, 0), v))).collect();
                        if st.failed.is_none() {
                            if let Some(swf) = st.as2_swf.take() {
                                match guard_phase(&inputs[index].input, "as2", || job.as2(index, &swf, &inputs[index].key, None)) {
                                    Ok((_, errors, found)) => {
                                        st.errors.extend(errors);
                                        let tail = found.into_iter().enumerate().map(|(j, visit)| ((usize::MAX, j), visit));
                                        visits.extend(tail);
                                    }
                                    Err(e) => {
                                        st.failed.get_or_insert(e);
                                    }
                                }
                            }
                        }
                        if let Some(slots) = ast_slots.as_ref() {
                            slots[index].lock().unwrap_or_else(PoisonError::into_inner).extend(visits);
                        }
                        match st.failed {
                            Some(e) => record(index, st.method_bodies, st.bytecode_bytes, Err(e)),
                            None => record(index, st.method_bodies, st.bytecode_bytes, Ok(BatchOutcome::new(0, st.errors))),
                        }
                        release_heavy(&sched, st.admitted_bytes, false);
                    } else {
                        let target = job.root().map(|root| root.join(&inputs[index].key));
                        let scripts_dir = target.as_ref().map(|t| t.join(Kind::Scripts.dir()));
                        let packed = guard_phase(&inputs[index].input, "render", || job.packs(index, &prepared, &chunk, &inputs[index].key, scripts_dir.as_deref()));
                        // The shared owner is released before the SWF can count as finished, and
                        // so before its admission is returned.
                        drop(chunk);
                        drop(prepared);
                        // A failed micro-batch still counts down: the last task reports the
                        // failure and returns the admission exactly once.
                        let done = {
                            let mut guard = merges.as_ref().expect("a write batch has shard state").lock().unwrap_or_else(PoisonError::into_inner);
                            let st = guard[index].as_mut().expect("shard state");
                            match packed {
                                Ok((files, errors, _)) => {
                                    st.files += files;
                                    st.errors.extend(errors);
                                }
                                Err(e) => {
                                    st.failed.get_or_insert(e);
                                }
                            }
                            st.remaining -= 1;
                            if st.remaining == 0 {
                                guard[index].take()
                            } else {
                                None
                            }
                        };
                        let Some(mut st) = done else { continue };
                        if st.failed.is_none() {
                            if let Some(swf) = st.as2_swf.take() {
                                match guard_phase(&inputs[index].input, "as2", || job.as2(index, &swf, &inputs[index].key, target.as_deref())) {
                                    Ok((files, errors, _)) => {
                                        st.files += files;
                                        st.errors.extend(errors);
                                    }
                                    Err(e) => {
                                        st.failed.get_or_insert(e);
                                    }
                                }
                            }
                        }
                        match st.failed {
                            Some(e) => record(index, st.method_bodies, st.bytecode_bytes, Err(e)),
                            None => record(index, st.method_bodies, st.bytecode_bytes, Ok(BatchOutcome::new(st.files, st.errors))),
                        }
                        release_heavy(&sched, st.admitted_bytes, false);
                    }
                }
            }
        }
    });
    let export = export_started.elapsed();

    // Keep one result per input even if a bookkeeping bug missed a slot.
    let results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
    let results = results
        .into_iter()
        .enumerate()
        .map(|(i, slot)| {
            slot.unwrap_or_else(|| BatchItemResult {
                method_bodies: 0,
                bytecode_bytes: 0,
                elapsed: prescan_started.elapsed(),
                outcome: Err(format!("{}: batch did not record a result for this input", inputs[i].input.display())),
            })
        })
        .collect();
    let visits = ast_slots.map(|slots| {
        slots
            .into_iter()
            .map(|slot| {
                let mut visits = slot.into_inner().unwrap_or_else(PoisonError::into_inner);
                visits.sort_by_key(|(key, _)| *key);
                visits.into_iter().map(|(_, visit)| visit).collect()
            })
            .collect()
    });
    (BatchStats { prescan, export, wall: wall.elapsed(), results, prescan_rounds: prescan_rounds.snapshot(), execute_rounds: execute_rounds.snapshot() }, visits)
}

/// Reads and parses one SWF under the load-phase panic boundary, so a broken input is one
/// error instead of an unwind through the caller. `phase` names the caller's stage, so the
/// prescan and the scheduled load of the same input are distinct and separately testable.
fn load_guarded(path: &Path, phase: &'static str, rounds: &RoundsAcc) -> Result<LoadedSwf, String> {
    guard_phase(path, phase, || load_swf(path, rounds)).and_then(|loaded| loaded)
}

/// The job's own load under the load-phase panic boundary: the same boundary, the job's load.
fn load_job_guarded<J: BatchJob>(job: &J, path: &Path, index: usize, key: &str, rounds: &RoundsAcc) -> Result<LoadedSwf, String> {
    guard_phase(path, "load", || job.load(path, index, key, rounds)).and_then(|loaded| loaded)
}

/// Exports one unsharded SWF into `<output_root>/<key>/` along the serial exporter's path,
/// writing each script as it is rendered.
fn export_loaded(loaded: LoadedSwf, key: &str, output_root: &Path, deobfuscate: bool) -> BatchOutcome {
    let target = output_root.join(key);
    let exporter = Exporter::with_parsed(&loaded.swf, loaded.abcs, deobfuscate);
    let (files, errors) = exporter.write_scripts(&target);
    BatchOutcome::new(files, errors)
}

/// Creates the script directories of a sharded SWF in the serial pack order, so the spelling
/// each directory keeps on a case-insensitive file system is the one the serial export creates
/// first, no matter which micro-batch writes first.
fn precreate_script_dirs(target: &Path, packs: &[PackPlan]) {
    if packs.is_empty() {
        return;
    }
    let scripts_dir = target.join(Kind::Scripts.dir());
    let _ = std::fs::create_dir_all(&scripts_dir);
    // Exact-case dedupe: a case-sensitive file system gets both spellings, a case-insensitive
    // one keeps the first.
    let mut seen: HashSet<&str> = HashSet::new();
    for p in packs {
        if let Some((parent, _)) = p.path.rsplit_once('/') {
            if seen.insert(parent) {
                let _ = std::fs::create_dir_all(scripts_dir.join(parent));
            }
        }
    }
}

/// Builds the shared owner of one eligible SWF: index, immutable context pieces and the pack
/// plan with serial-order paths. `Err` hands the item back to the whole-SWF serial path when
/// any ABC can not be proven order-independent. Only the in-file tests use this full-planning
/// form; the scheduler calls [`prepare_with`] so a selective run skips the AS1/2 scan.
#[cfg(test)]
fn prepare(item: LoadedSwf, deobfuscate: bool) -> Result<PreparedPlan, LoadedSwf> {
    prepare_with(item, deobfuscate, true)
}

/// [`prepare`] that keeps the SWF for its AS1/2 tail only when `keep_as2` is set. Selective
/// mode passes false, so the AS1/2 tree is not even scanned.
fn prepare_with(mut item: LoadedSwf, deobfuscate: bool, keep_as2: bool) -> Result<PreparedPlan, LoadedSwf> {
    // The inspection load's index is reused; the plain load builds its own. Taken before
    // `item` is moved, so the `Err` return keeps the whole item.
    let index: Arc<crate::abc::decomp::index::AbcIndex> = item.index.take().unwrap_or_else(|| crate::abc::decomp::index_for(&item.abcs.iter().map(|(_, a)| a).collect::<Vec<_>>()));
    let swf_ctx = SwfContext::of(&item.swf);
    let embeds = Exporter::new(&item.swf).as3_embeds(false);
    let mut ctxs = Vec::with_capacity(item.abcs.len());
    for (_, abc) in &item.abcs {
        let custom_ns = index.custom_namespaces(abc);
        if !abc_shard_safe(abc, &custom_ns) {
            return Err(item);
        }
        ctxs.push(ShardCtx { custom_ns, display_ns: crate::abc::usages::colliding_multinames(abc) });
    }
    // Enumerate the packs in serial order and assign their final paths with the same
    // lowercase dedupe the serial export applies.
    let mut packs: Vec<PackPlan> = Vec::new();
    let mut used: HashSet<String> = HashSet::new();
    for (ai, (_, abc)) in item.abcs.iter().enumerate() {
        let ctx = pack_ctx(abc, &ctxs[ai], &index, &swf_ctx, &embeds, deobfuscate);
        for script in 0..abc.scripts.len() {
            for (pi, pack) in script::packs(&ctx, script).into_iter().enumerate() {
                let (rel, _) = pack_rel_path(abc, script, &pack.traits, &ctx.names(), &ctx.ids, ".as", false);
                let path = unique_pack_path(rel, ".as", &mut used);
                let weight = pack_weight(abc, script, &pack.traits);
                packs.push(PackPlan { order: packs.len(), abc: ai, script, pack: pi, traits: pack.traits, is_simple: pack.is_simple, path, weight });
            }
        }
    }
    // The SWF itself is kept only for its AS1/2 scripts; a pure AS3 SWF is released here.
    let has_as2 = keep_as2 && !crate::action::scripts::export_paths(&crate::action::scripts::tree(&item.swf)).is_empty();
    let LoadedSwf { swf, abcs, method_bodies, bytecode_bytes, inspection, index: _, abc_trust, ctx_seeds: _ } = item;
    let as2_swf = has_as2.then_some(swf);
    let abc_trust = if abc_trust.is_empty() { vec![true; abcs.len()] } else { abc_trust };
    Ok(PreparedPlan { prepared: Arc::new(Prepared { abcs, index, swf_ctx, embeds, ctxs, abc_trust }), packs, as2_swf, method_bodies, bytecode_bytes, inspection })
}

/// Renders one micro-batch of packs with one context per ABC involved and writes each file
/// right after it is rendered; no rendered text outlives its pack.
fn render_and_write_packs(prepared: &Prepared, chunk: &[PackPlan], scripts_dir: &Path, deobfuscate: bool, report_panic: bool) -> (usize, Vec<String>) {
    let mut ctxs: HashMap<usize, Ctx<'_>> = HashMap::new();
    let (mut files, mut errors) = (0usize, Vec::new());
    for p in chunk {
        let ctx = ctxs.entry(p.abc).or_insert_with(|| pack_ctx(&prepared.abcs[p.abc].1, &prepared.ctxs[p.abc], &prepared.index, &prepared.swf_ctx, &prepared.embeds, deobfuscate));
        let pack = Pack { script: p.script, traits: p.traits.clone(), is_simple: p.is_simple };
        let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            shard_tests::panic_if_armed(&scripts_dir.join(&p.path), "pack-source");
            script::pack_source(ctx, &pack)
        })).unwrap_or_else(|_| {
            if report_panic {
                errors.push(format!("{}: decompilation error", p.path));
            }
            "/*\r\n * Decompilation error\r\n */\r\n".into()
        });
        match write_exported_fast(scripts_dir, &p.path, text.as_bytes()) {
            Ok(()) => files += 1,
            Err(e) => errors.push(e),
        }
    }
    (files, errors)
}

/// Visits one micro-batch of packs with one context per ABC involved. The visitor runs and
/// the converted bodies are dropped on this worker thread; a panic in the conversion or in
/// the visitor is reported against that pack's path and the rest of the chunk continues.
fn visit_packs<R: Send>(prepared: &Prepared, chunk: &[PackPlan], visitor: &(impl Fn(&str, ScriptAst<'_>) -> R + Sync), deobfuscate: bool) -> (Vec<(usize, AstVisit<R>)>, Vec<String>) {
    let mut ctxs: HashMap<usize, Ctx<'_>> = HashMap::new();
    let (mut visits, mut errors) = (Vec::new(), Vec::new());
    for p in chunk {
        let ctx = ctxs.entry(p.abc).or_insert_with(|| pack_ctx(&prepared.abcs[p.abc].1, &prepared.ctxs[p.abc], &prepared.index, &prepared.swf_ctx, &prepared.embeds, deobfuscate));
        let pack = Pack { script: p.script, traits: p.traits.clone(), is_simple: p.is_simple };
        let seen = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            script::inspect_pack(ctx, &pack, |ast| visitor(&p.path, ScriptAst::As3 { ctx, pack: &pack, ast }))
        }));
        match seen {
            Ok(value) => visits.push((p.order, AstVisit { path: p.path.clone(), value })),
            Err(_) => errors.push(format!("{}: decompilation error", p.path)),
        }
    }
    (visits, errors)
}

/// Builds a pack context from the prepared, immutable pieces; `ids` stays fresh per context.
fn pack_ctx<'a>(abc: &'a Abc, shard: &'a ShardCtx, index: &'a Arc<crate::abc::decomp::index::AbcIndex>, swf_ctx: &SwfContext, embeds: &HashMap<String, Vec<String>>, deobfuscate: bool) -> Ctx<'a> {
    Ctx {
        abc,
        ids: IdentsPool::default(),
        custom_ns: shard.custom_ns.clone(),
        display_ns: shard.display_ns.clone(),
        cfg: Config { file_writer: true, deobfuscate, ..Default::default() },
        swf_version: swf_ctx.version,
        index: Some(index.clone()),
        doc: swf_ctx.doc.clone(),
        embeds: embeds.clone(),
        fla: false,
    }
}

/// Whether every identifier the pack path can print for this ABC prints order-independently.
///
/// The strings that reach `Idents::print` are the ABC's own constant pool (multiname names,
/// namespace names, string constants) with their dotted segments and API-mark-stripped
/// variants, plus the custom namespace names the index resolves for this ABC, which may come
/// from the player library through `ns_value_to_name`. A hit is order-safe only when its stem
/// is a valid name and no two raws share a stem: every pool then assigns the same stem no
/// matter which packs it rendered, and repeated raws are cached lookups of the same entry.
/// The check is conservative: unused pooled strings may make it fail even when the printed
/// subset is order-independent. It also gates selective export before its predicate: skipping
/// packs would otherwise change that shared identifier pool.
pub(super) fn abc_shard_safe(abc: &Abc, custom_ns: &HashMap<String, Dotted>) -> bool {
    fn add_names<'a>(name: &'a str, raw: &mut rustc_hash::FxHashSet<&'a str>, stems: &mut rustc_hash::FxHashSet<String>) -> bool {
        [name, strip_api_mark(name)].into_iter().flat_map(|name| name.split('.')).all(|part| {
            if !allocates_ident(part) || !raw.insert(part) {
                return true;
            }
            let stem = embed_stem(part).expect("allocates_ident implies an embed stem");
            is_valid_name(&stem) && stems.insert(stem)
        })
    }
    let mut raw = rustc_hash::FxHashSet::default();
    let mut stems = rustc_hash::FxHashSet::default();
    abc.constants.strings.iter().map(String::as_str)
        .chain(custom_ns.values().flat_map(|d| d.0.iter().map(|p| p.name.as_str())))
        .all(|name| add_names(name, &mut raw, &mut stems))
}

/// Reachable method bodies of a pack: the script initializer, the pack's trait methods and
/// the initializers plus member methods of its classes. Bodies of nested functions inside
/// method bodies are secondary weight and omitted. Every reference is read with a safe get:
/// a corrupt ABC (a method/class index outside its pool) contributes no weight here, and the
/// damage stays where the inventory records it.
pub(crate) fn pack_weight(abc: &Abc, script: usize, traits: &[usize]) -> u64 {
    let (mut n, mut bytes) = (0u64, 0u64);
    let mut methods: Vec<usize> = Vec::new();
    if let Some(s) = abc.scripts.get(script) {
        methods.push(s.init);
    }
    let Some(s) = abc.scripts.get(script) else { return 0 };
    for &t in traits {
        let Some(tr) = s.traits.get(t) else { continue };
        match &tr.data {
            crate::abc::TraitData::Method { method, .. } | crate::abc::TraitData::Getter { method, .. } | crate::abc::TraitData::Setter { method, .. } => methods.push(*method),
            crate::abc::TraitData::Class { class, .. } => {
                let class = *class;
                if let Some(inst) = abc.instances.get(class) {
                    methods.push(inst.iinit);
                    let class_traits: &[crate::abc::Trait] = abc.classes.get(class).map(|c| c.traits.as_slice()).unwrap_or(&[]);
                    for t2 in inst.traits.iter().chain(class_traits.iter()) {
                        if let crate::abc::TraitData::Method { method, .. } | crate::abc::TraitData::Getter { method, .. } | crate::abc::TraitData::Setter { method, .. } = &t2.data {
                            methods.push(*method);
                        }
                    }
                }
                if let Some(c) = abc.classes.get(class) {
                    methods.push(c.cinit);
                }
            }
            _ => {}
        }
    }
    for m in methods {
        if let Some(b) = abc.body(m) {
            n += 1;
            bytes += b.code.len() as u64;
        }
    }
    n + bytes
}

#[cfg(test)]
mod shard_tests {
    use super::*;

    // Each input path belongs to one test, even when worker threads hit the same phase.
    static PANICS: std::sync::LazyLock<Mutex<HashSet<(PathBuf, &'static str)>>> = std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

    fn arm_panic(input: &Path, phase: &'static str) {
        PANICS.lock().unwrap().insert((input.to_path_buf(), phase));
    }

    #[test]
    fn pack_paths_fold_like_the_file_system() {
        let mut used = HashSet::new();
        let a = unique_pack_path("AΣ1.as".into(), ".as", &mut used);
        let b = unique_pack_path("Aσ1.as".into(), ".as", &mut used);
        let c = unique_pack_path("aς1.as".into(), ".as", &mut used);
        assert_eq!([a.as_str(), b.as_str(), c.as_str()], ["AΣ1.as", "Aσ1_2.as", "aς1_3.as"]);
        assert_ne!(super::super::fold_case("ß"), super::super::fold_case("SS"));
    }

    pub(super) fn panic_if_armed(input: &Path, phase: &'static str) {
        let armed = PANICS.lock().unwrap().remove(&(input.to_path_buf(), phase));
        if armed {
            panic!("injected {phase} panic");
        }
    }
    use crate::abc::pool::{mn, ns, str_id};
    use crate::abc::{Class, Instance, MethodBody, MethodInfo, Multiname, Script, Trait, TraitData};
    use crate::export::parse_abc_tags;

    fn abc_with(strings: &[&str]) -> Abc {
        let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
        abc.constants.strings.extend(strings.iter().map(|s| s.to_string()));
        abc
    }

    fn add_method(abc: &mut Abc, next: &mut usize) -> usize {
        let m = *next;
        *next += 1;
        abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
        abc.bodies.push(MethodBody { method: m, max_stack: 1, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code: vec![0xD0, 0x48, 0x47], exceptions: vec![], traits: vec![] });
        m
    }

    /// One ABC of `classes` classes with `methods` instance methods each; class 0/1 collide
    /// in file name so the serial dedupe produces the `_2` form.
    pub(crate) fn synth_abc(tag: usize, classes: usize, methods: usize, extra: &[&str]) -> Abc {
        let mut abc = abc_with(extra);
        let pkg = ns(&mut abc, crate::abc::ns_kind::PACKAGE, "");
        let mut next = 0usize; // method 0 is the script initializer, pushed right below
        add_method(&mut abc, &mut next);
        let mut script_traits = Vec::new();
        for c in 0..classes {
            let name = match c {
                0 => "Dup".to_string(),
                1 => "dup".to_string(),
                _ => format!("Dup{c}"),
            };
            let cname = str_id(&mut abc, &name);
            let qname = mn(&mut abc, Multiname::QName { attr: false, ns: pkg, name: cname });
            let iinit = add_method(&mut abc, &mut next);
            let cinit = add_method(&mut abc, &mut next);
            let mut itraits = Vec::new();
            for k in 0..methods {
                let m = add_method(&mut abc, &mut next);
                let mname = str_id(&mut abc, &format!("m{tag}_{c}_{k}"));
                let tmn = mn(&mut abc, Multiname::QName { attr: false, ns: pkg, name: mname });
                itraits.push(Trait { name: tmn, attrs: 0, data: TraitData::Method { disp_id: 0, method: m }, metadata: vec![] });
            }
            abc.instances.push(Instance { name: qname, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: itraits });
            abc.classes.push(Class { cinit, traits: vec![] });
            script_traits.push(Trait { name: qname, attrs: 0, data: TraitData::Class { slot_id: c, class: c }, metadata: vec![] });
        }
        abc.scripts.push(Script { init: 0, traits: script_traits });
        abc
    }

    #[test]
    fn guard_decisions() {
        assert!(abc_shard_safe(&abc_with(&[]), &Default::default()));
        // Unique, valid stems stay sharded under the extended guard.
        assert!(abc_shard_safe(&abc_with(&["Embed$0-1", "Other$2-3ByteArray"]), &Default::default()));
        // Two raws sharing a stem are order-sensitive; an invalid stem never shards.
        assert!(!abc_shard_safe(&abc_with(&["Embed$0-1", "Embed$0-2"]), &Default::default()));
        // A stem that is a reserved word can never be assigned as printed name.
        assert!(!abc_shard_safe(&abc_with(&["if$0-1"]), &Default::default()));
        // Custom namespace names are scanned too: they can come from the player library, and
        // a stem that is a reserved word can never be assigned as printed name.
        let mut custom: HashMap<String, Dotted> = Default::default();
        custom.insert("uri".to_string(), Dotted::parse_with_suffix("if$0-1"));
        assert!(!abc_shard_safe(&abc_with(&[]), &custom));
        // A segment of a dotted name counts as well.
        let mut custom: HashMap<String, Dotted> = Default::default();
        custom.insert("uri".to_string(), Dotted::parse_with_suffix("a.if$0-1"));
        assert!(!abc_shard_safe(&abc_with(&[]), &custom));
    }

    #[test]
    fn a_heavy_swf_plans_pack_micro_batches() {
        let corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../corpus/libsrc/ffdec_lib/testdata/as2/as2.swf");
        let Ok(data) = std::fs::read(&corpus) else {
            eprintln!("test corpus not found; skipping");
            return;
        };
        let mut swf = Swf::parse(&data).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(b"abc0");
        body.push(0);
        body.extend_from_slice(&synth_abc(0, 40, 12, &[]).to_bytes());
        let at = swf.timeline.tags.iter().position(|t| t.code == crate::tags::code::END).unwrap_or(swf.timeline.tags.len());
        swf.insert_tag(&[at], crate::tags::Tag::new(crate::tags::code::DO_ABC2, body)).unwrap();
        let abcs = parse_abc_tags(&swf);
        let abc0 = &abcs[0].1;
        for (si, s) in abc0.scripts.iter().enumerate() {
            assert!(s.init < abc0.methods.len(), "script {si} init {}", s.init);
            for (ti, t) in s.traits.iter().enumerate() {
                if let TraitData::Method { method, .. } | TraitData::Getter { method, .. } | TraitData::Setter { method, .. } = &t.data {
                    assert!(*method < abc0.methods.len(), "script {si} trait {ti} method {method}");
                }
            }
        }
        for (ci, inst) in abc0.instances.iter().enumerate() {
            assert!(inst.iinit < abc0.methods.len(), "instance {ci} iinit {}", inst.iinit);
            for (ti, t) in inst.traits.iter().enumerate() {
                if let TraitData::Method { method, .. } = &t.data {
                    assert!(*method < abc0.methods.len(), "instance {ci} trait {ti} method {method}");
                }
            }
        }
        for (ci, c) in abc0.classes.iter().enumerate() {
            assert!(c.cinit < abc0.methods.len(), "class {ci} cinit {}", c.cinit);
        }
        let bodies: usize = abcs.iter().map(|(_, a)| a.bodies.len()).sum();
        assert!(bodies > PACK_SHARD_MIN_BODIES, "{bodies} bodies");
        let item = LoadedSwf { swf, abcs, method_bodies: bodies, bytecode_bytes: 1000, inspection: None, index: None, abc_trust: Vec::new(), ctx_seeds: Vec::new() };
        let prepared = prepare(item, false).ok().expect("the clean ABC shards");
        // 40 class packs plus the script's own trailing pack.
        assert_eq!(prepared.packs.len(), 41, "one pack per class trait");
        assert!(prepared.packs.iter().any(|p| p.path == "script_0.as"), "the trailing script pack");
        // The plan carries the serial dedupe: the colliding class names get the _2 form.
        assert!(prepared.packs.iter().any(|p| p.path == "Dup.as"), "{:?}", prepared.packs.iter().map(|p| p.path.clone()).collect::<Vec<_>>());
        assert!(prepared.packs.iter().any(|p| p.path == "dup_2.as"), "{:?}", prepared.packs.iter().map(|p| p.path.clone()).collect::<Vec<_>>());
        assert_eq!(prepared.method_bodies, bodies);
        // An ABC with conflicting embed stems falls back to the whole-SWF path.
        let swf = Swf::parse(&std::fs::read(&corpus).unwrap()).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(b"abc0");
        body.push(0);
        body.extend_from_slice(&synth_abc(0, 40, 12, &["Embed$0-1", "if$0-1"]).to_bytes());
        let mut swf = swf;
        let at = swf.timeline.tags.iter().position(|t| t.code == crate::tags::code::END).unwrap_or(swf.timeline.tags.len());
        swf.insert_tag(&[at], crate::tags::Tag::new(crate::tags::code::DO_ABC2, body)).unwrap();
        let abcs = parse_abc_tags(&swf);
        let item = LoadedSwf { swf, abcs, method_bodies: bodies, bytecode_bytes: 1000, inspection: None, index: None, abc_trust: Vec::new(), ctx_seeds: Vec::new() };
        assert!(prepare(item, false).is_err(), "an ambiguous ABC keeps the whole SWF serial");
    }

    /// One self-contained SWF with a synthesized ABC; `unreferenced_code` adds three method
    /// bodies no trait reaches, so they count toward the admission budget but are never
    /// rendered and never weighted.
    fn write_swf(dir: &Path, name: &str, classes: usize, methods: usize, unreferenced_code: usize) -> PathBuf {
        write_swf_extra(dir, name, classes, methods, unreferenced_code, &[])
    }

    /// `write_swf` with extra constant-pool strings, used to put the ABC over the guard.
    fn write_swf_extra(dir: &Path, name: &str, classes: usize, methods: usize, unreferenced_code: usize, extra: &[&str]) -> PathBuf {
        let mut abc = synth_abc(0, classes, methods, extra);
        for _ in 0..3 {
            let m = abc.methods.len();
            abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
            abc.bodies.push(MethodBody { method: m, max_stack: 1, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code: vec![0x47; unreferenced_code], exceptions: vec![], traits: vec![] });
        }
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(b"abc0");
        body.push(0);
        body.extend_from_slice(&abc.to_bytes());
        let mut swf = Swf::new(
            10,
            crate::types::Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
            24.0,
            1,
            vec![crate::tags::Tag::new(crate::tags::code::SHOW_FRAME, vec![]), crate::tags::Tag::new(crate::tags::code::END, vec![])],
        );
        let actions = crate::action::asm::parse_pcode("Push 42
Trace", 10).unwrap().to_bytes();
        swf.insert_tag(&[0], crate::tags::Tag::new(crate::tags::code::DO_ACTION, actions)).unwrap();
        let at = swf.timeline.tags.iter().position(|t| t.code == crate::tags::code::END).unwrap();
        swf.insert_tag(&[at], crate::tags::Tag::new(crate::tags::code::DO_ABC2, body)).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, swf.save(&crate::SaveOptions { compression: crate::Compression::None, encrypt: false }).unwrap()).unwrap();
        path
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("lumen-batch-unit-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// Runs one batch with a wall-clock bound, so a leaked admission shows up as a failed test
    /// instead of a hung suite.
    fn run_bounded(threads: usize, inputs: &[BatchInput], root: &Path) -> BatchStats {
        let (tx, rx) = std::sync::mpsc::channel();
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let inputs = inputs.to_vec();
        let root = root.to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(batch(&pool, &inputs, &root, false));
        });
        rx.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|_| panic!("batch did not finish within 60s: a worker is blocked"))
    }

    fn error_of<'a>(stats: &'a BatchStats, i: usize) -> &'a str {
        stats.results[i].outcome.as_ref().err().map(String::as_str).unwrap_or_else(|| panic!("input {i} was expected to fail"))
    }

    fn files_of(stats: &BatchStats, i: usize) -> usize {
        stats.results[i].outcome.as_ref().unwrap_or_else(|e| panic!("input {i} was expected to export: {e}")).files
    }

    /// 561 bodies: above `PACK_SHARD_MIN_BODIES`, so it takes the sharded heavy path.
    fn write_heavy(dir: &Path, name: &str) -> PathBuf {
        write_swf(dir, name, 40, 12, 0)
    }

    /// 13 bodies: the whole-SWF serial path.
    fn write_light(dir: &Path, name: &str) -> PathBuf {
        write_swf(dir, name, 3, 2, 0)
    }

    #[test]
    fn a_single_worker_reports_input_panics_in_place_and_recovers() {
        let root = temp_root("one-worker-panic");
        let a = write_light(&root, "a.swf");
        let load_boom = write_light(&root, "load-boom.swf");
        let export_boom = write_light(&root, "export-boom.swf");
        let d = write_light(&root, "d.swf");
        let inputs = [
            BatchInput { input: a, key: "a".into() },
            BatchInput { input: load_boom.clone(), key: "load-boom".into() },
            BatchInput { input: export_boom.clone(), key: "export-boom".into() },
            BatchInput { input: d, key: "d".into() },
        ];
        arm_panic(&load_boom, "load");
        arm_panic(&export_boom, "export");
        let stats = run_bounded(1, &inputs, &root.join("out"));
        assert_eq!(stats.results.len(), inputs.len(), "one slot per input");
        let e = error_of(&stats, 1);
        assert!(e.contains("load panicked"), "{e}");
        assert!(e.contains(&load_boom.display().to_string()), "{e}");
        let e = error_of(&stats, 2);
        assert!(e.contains("export panicked"), "{e}");
        assert!(e.contains(&export_boom.display().to_string()), "{e}");
        // The ordered single pass keeps going: both neighbours of a panic exported.
        assert!(files_of(&stats, 0) > 0);
        assert!(files_of(&stats, 3) > 0);
        assert!(stats.results[0].elapsed <= stats.results[3].elapsed, "elapsed stays cumulative");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn parallel_prescan_and_whole_panics_stay_per_input() {
        let root = temp_root("prescan-panic");
        let a = write_light(&root, "a.swf");
        let scan_boom = write_light(&root, "scan-boom.swf");
        let c = write_light(&root, "c.swf");
        let whole_boom = write_light(&root, "whole-boom.swf");
        let inputs = [
            BatchInput { input: a, key: "a".into() },
            BatchInput { input: scan_boom.clone(), key: "scan-boom".into() },
            BatchInput { input: c, key: "c".into() },
            BatchInput { input: whole_boom.clone(), key: "whole-boom".into() },
        ];
        arm_panic(&scan_boom, "prescan");
        arm_panic(&whole_boom, "export");
        let stats = run_bounded(4, &inputs, &root.join("out"));
        assert_eq!(stats.results.len(), inputs.len());
        let e = error_of(&stats, 1);
        assert!(e.contains("prescan panicked"), "{e}");
        assert_eq!(stats.results[1].method_bodies, 0, "a prescan failure carries no weights");
        let e = error_of(&stats, 3);
        assert!(e.contains("export panicked"), "{e}");
        assert!(stats.results[3].method_bodies > 0, "a whole export failure keeps the load weights");
        assert!(files_of(&stats, 0) > 0);
        assert!(files_of(&stats, 2) > 0);
        assert!(!root.join("out").join("scan-boom").exists(), "the failed input wrote nothing");
        std::fs::remove_dir_all(&root).ok();
    }

    /// A heavy input whose admission exceeds the budget together with any other: two such
    /// inputs can never be in flight at once, so a leaked admission deadlocks the batch.
    fn write_over_budget_heavy(dir: &Path, name: &str) -> PathBuf {
        write_swf(dir, name, 40, 12, 600_000)
    }

    /// Over-budget heavy input whose ABC also fails the order-independent guard: the scheduled
    /// path hands it to the whole-SWF serial export while still holding its admission.
    fn write_over_budget_heavy_ambiguous(dir: &Path, name: &str) -> PathBuf {
        write_swf_extra(dir, name, 40, 12, 600_000, &["Embed$0-1", "Embed$0-2"])
    }

    #[test]
    fn a_heavy_load_panic_returns_the_admission_to_the_next_heavy() {
        let root = temp_root("heavy-load-panic");
        let big = write_over_budget_heavy(&root, "big.swf");
        let next = write_heavy(&root, "next.swf");
        let inputs = [BatchInput { input: big.clone(), key: "big".into() }, BatchInput { input: next, key: "next".into() }];
        arm_panic(&big, "load");
        // Two workers, two heavy slots allowed, but the bytes budget keeps `next` waiting
        // until `big` returns its admission.
        let stats = run_bounded(2, &inputs, &root.join("out"));
        let e = error_of(&stats, 0);
        assert!(e.contains("load panicked"), "{e}");
        assert!(files_of(&stats, 1) > 0, "the next heavy ran after the admission returned");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_heavy_prepare_panic_returns_the_admission_to_the_next_heavy() {
        let root = temp_root("heavy-prepare-panic");
        let big = write_over_budget_heavy(&root, "big.swf");
        let next = write_heavy(&root, "next.swf");
        let inputs = [BatchInput { input: big.clone(), key: "big".into() }, BatchInput { input: next, key: "next".into() }];
        arm_panic(&big, "prepare");
        let stats = run_bounded(2, &inputs, &root.join("out"));
        let e = error_of(&stats, 0);
        assert!(e.contains("prepare panicked"), "{e}");
        // The metrics captured at load are kept for the failure.
        assert!(stats.results[0].method_bodies > PACK_SHARD_MIN_BODIES);
        assert!(stats.results[0].bytecode_bytes > MAX_ACTIVE_HEAVY_BYTECODE_BYTES);
        assert!(files_of(&stats, 1) > 0);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_heavy_ambiguous_abc_falls_back_to_serial_and_returns_the_admission() {
        let root = temp_root("heavy-serial-fallback");
        let big = write_over_budget_heavy_ambiguous(&root, "big.swf");
        let next = write_heavy(&root, "next.swf");
        let inputs = [BatchInput { input: big.clone(), key: "big".into() }, BatchInput { input: next, key: "next".into() }];
        // `prepare_with` rejects this ABC, so the scheduled path hands the loaded SWF back to
        // the whole-SWF serial export. That export must finish and return the admission, or
        // the byte budget keeps the next heavy from ever starting.
        let stats = run_bounded(2, &inputs, &root.join("out"));
        let big_outcome = stats.results[0].outcome.as_ref().expect("an ambiguous heavy ABC falls back to the serial export");
        assert!(big_outcome.errors.is_empty(), "{:?}", big_outcome.errors);
        assert!(big_outcome.files > 0, "the serial fallback wrote no scripts");
        assert!(stats.results[0].method_bodies > PACK_SHARD_MIN_BODIES);
        assert!(stats.results[0].bytecode_bytes > MAX_ACTIVE_HEAVY_BYTECODE_BYTES);
        assert!(files_of(&stats, 1) > 0, "the next heavy ran after the admission returned");
        // The fallback is byte-for-byte the serial export, AS1/2 tail included.
        let data = std::fs::read(&big).unwrap();
        let swf = Swf::parse(&data).unwrap();
        let expected = root.join("expected");
        let (want_files, want_errors) = Exporter::new(&swf).write_scripts(&expected);
        assert!(want_errors.is_empty(), "{want_errors:?}");
        assert_eq!(big_outcome.files, want_files, "the fallback wrote the serial export's file count");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn filtered_shard_reports_pack_panic_and_writes_placeholder() {
        let root = temp_root("filtered-pack-panic");
        let input = write_over_budget_heavy(&root, "heavy.swf");
        let swf = Swf::parse(&std::fs::read(&input).unwrap()).unwrap();
        let paths = Exporter::new(&swf).as3_pack_sources(false, false).0;
        let pack = &paths[0].0;
        let out = root.join("out");
        let target = out.join("heavy").join(Kind::Scripts.dir()).join(pack);
        arm_panic(&target, "pack-source");
        let pool = BigStackPool::new(2, 8 << 20).unwrap();
        let inputs = [BatchInput { input, key: "heavy".into() }];
        let stats = batch_filtered(&pool, &inputs, &out, false, |_, _| true);
        assert_eq!(stats.results[0].outcome.as_ref().unwrap().errors, vec![format!("{pack}: decompilation error")]);
        assert!(std::fs::read_to_string(target).unwrap().contains("Decompilation error"));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_failed_shard_reports_once_and_returns_the_admission() {
        let root = temp_root("shard-panic");
        let big = write_over_budget_heavy(&root, "big.swf");
        let next = write_heavy(&root, "next.swf");
        let inputs = [BatchInput { input: big.clone(), key: "big".into() }, BatchInput { input: next, key: "next".into() }];
        // One micro-batch panics; the rest of the SWF's packs still run and count down, and
        // the last one settles the input exactly once.
        arm_panic(&big, "render");
        let stats = run_bounded(2, &inputs, &root.join("out"));
        let e = error_of(&stats, 0);
        assert!(e.contains("render panicked"), "{e}");
        assert!(stats.results[0].method_bodies > PACK_SHARD_MIN_BODIES, "the failure keeps the load metrics");
        assert!(files_of(&stats, 1) > 0, "the next heavy ran after the admission returned");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_final_as2_panic_fails_the_input_once_and_the_batch_continues() {
        let root = temp_root("as2-panic");
        let heavy = write_over_budget_heavy(&root, "heavy-as2.swf");
        let next = write_heavy(&root, "next.swf");
        let inputs = [BatchInput { input: heavy.clone(), key: "heavy".into() }, BatchInput { input: next, key: "next".into() }];
        // The AS1/2 write runs on the task that finishes the sharded SWF; its panic fails the
        // input and still returns that task's admission.
        arm_panic(&heavy, "as2");
        let stats = run_bounded(4, &inputs, &root.join("out"));
        let e = error_of(&stats, 0);
        assert!(e.contains("as2 panicked"), "{e}");
        assert!(e.contains(&heavy.display().to_string()), "{e}");
        assert!(files_of(&stats, 1) > 0, "the batch continued after the AS1/2 panic");
        // The packs of the broken SWF were still streamed before the AS1/2 phase ran.
        let scripts = root.join("out").join("heavy").join(Kind::Scripts.dir());
        assert!(std::fs::read_dir(&scripts).map(|d| d.count() > 0).unwrap_or(false), "packs were written before the AS1/2 phase");
        std::fs::remove_dir_all(&root).ok();
    }
}
