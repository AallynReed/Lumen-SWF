//! Batch script export: prescanned, LPT-scheduled export of many SWFs on one pool of
//! large-stack workers. Heavy SWFs are sharded into pack micro-batches that share one
//! prepared, read-only owner per SWF.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use super::unique_pack_path;
use super::{parse_abc_tags, write_exported, Exporter, Kind, Options};
use crate::abc::decomp::ctx::{Config, Ctx};
use crate::abc::decomp::names::{allocates_ident, embed_stem, is_valid_name, strip_api_mark, Dotted, Idents as IdentsPool};
use crate::abc::decomp::pool::BigStackPool;
use crate::abc::decomp::script::{self, Pack};
use crate::abc::decomp::SwfContext;
use crate::abc::{ns_kind, Abc};
use crate::Swf;

/// SWFs with more method bodies than this are sharded into pack micro-batches; all others
/// keep the whole-SWF export path.
const PACK_SHARD_MIN_BODIES: usize = 500;
/// Target size of one pack micro-batch; the last chunk of a SWF may be smaller.
const PACKS_PER_MICRO_BATCH: usize = 12;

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

/// Statistics of one `batch` run.
#[derive(Debug)]
pub struct BatchStats {
    /// Wall clock of the prescan phase: read, `Swf::parse`, ABC tag parse and weighting.
    /// It builds no type index and no SWF context.
    pub prescan: Duration,
    /// Wall clock of the scheduled export phase (plan, pack shards and whole-SWF tasks).
    pub export: Duration,
    /// Total wall clock.
    pub wall: Duration,
    /// One result per input, in input order.
    pub results: Vec<BatchItemResult>,
}

/// Metadata parsed once by the prescan and moved to the exporting worker.
struct PrescanItem {
    swf: Swf,
    abcs: Vec<(Vec<usize>, Abc)>,
    method_bodies: usize,
    bytecode_bytes: u64,
}

impl PrescanItem {
    /// The export weight of an unsharded SWF.
    fn weight(&self) -> u64 {
        self.method_bodies as u64 + self.bytecode_bytes
    }
}

enum Prescan {
    Ok(PrescanItem),
    Failed(String, Duration),
}

/// The immutable per-SWF state the pack shards share: parsed once, indexed once, read-only
/// afterwards. The element positions of `abcs` are stable from the index build on, so every
/// shard can rely on the addresses behind the index.
struct Prepared {
    swf: Swf,
    abcs: Vec<(Vec<usize>, Abc)>,
    index: Arc<crate::abc::decomp::index::AbcIndex>,
    swf_ctx: SwfContext,
    embeds: HashMap<String, Vec<String>>,
    /// Per ABC: the context pieces that do not depend on rendering order.
    ctxs: Vec<ShardCtx>,
    /// Every pack of the SWF in serial abc → script → pack order, with its final path.
    packs: Vec<PackPlan>,
    method_bodies: usize,
    bytecode_bytes: u64,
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
    traits: Vec<usize>,
    is_simple: bool,
    /// Final relative path under `<key>/scripts/`, deduped in serial order.
    path: String,
    weight: u64,
}

/// Exports the scripts of every input into `output_root/<key>/scripts/...` on the pool's
/// large-stack workers.
///
/// The prescan reads and parses each SWF in parallel and weights it by its bytecode. SWFs
/// with more than [`PACK_SHARD_MIN_BODIES`] method bodies are planned once (index, pack list,
/// serial paths) and then sharded into pack micro-batches that share the prepared owner;
/// everything else exports as a whole through the serial path. All tasks are taken longest
/// first from one flat queue, so several workers render packs of the same heavy SWF while
/// others handle whole SWFs. Per-SWF failures do not stop the batch: they are collected in
/// `results`, and the caller decides the exit code.
pub fn batch(pool: &BigStackPool, inputs: &[BatchInput], output_root: &Path, deobfuscate: bool) -> BatchStats {
    let wall = Instant::now();
    let prescan_started = Instant::now();

    // The prescan only reads and parses: the type index and the SWF context are built by the
    // plan phase for sharded SWFs and by the exporting worker otherwise.
    let scanned: Vec<Prescan> = pool.install(|| {
        inputs
            .par_iter()
            .map(|inp| {
                let data = match std::fs::read(&inp.input) {
                    Ok(d) => d,
                    Err(e) => return Prescan::Failed(format!("{}: {e}", inp.input.display()), prescan_started.elapsed()),
                };
                let swf = match Swf::parse(&data) {
                    Ok(s) => s,
                    Err(e) => return Prescan::Failed(format!("{}: {e}", inp.input.display()), prescan_started.elapsed()),
                };
                let abcs = parse_abc_tags(&swf);
                let (method_bodies, bytecode_bytes) = abcs
                    .iter()
                    .fold((0usize, 0u64), |(n, b), (_, a)| (n + a.bodies.len(), b + a.bodies.iter().map(|body| body.code.len() as u64).sum::<u64>()));
                Prescan::Ok(PrescanItem { swf, abcs, method_bodies, bytecode_bytes })
            })
            .collect()
    });
    let prescan = prescan_started.elapsed();

    let mut results: Mutex<Vec<Option<BatchItemResult>>> = Mutex::new((0..inputs.len()).map(|_| None).collect());
    let mut scan_stats = vec![(0usize, 0u64); inputs.len()];
    let (whole, eligible): (Vec<(usize, PrescanItem)>, Vec<(usize, PrescanItem)>) = {
        let mut whole = Vec::new();
        let mut eligible = Vec::new();
        for (i, item) in scanned.into_iter().enumerate() {
            match item {
                Prescan::Ok(p) => {
                    scan_stats[i] = (p.method_bodies, p.bytecode_bytes);
                    if p.method_bodies > PACK_SHARD_MIN_BODIES {
                        eligible.push((i, p));
                    } else {
                        whole.push((i, p));
                    }
                }
                Prescan::Failed(e, elapsed) => results.lock().expect("batch results")[i] = Some(BatchItemResult { method_bodies: 0, bytecode_bytes: 0, elapsed, outcome: Err(e) }),
            }
        }
        (whole, eligible)
    };

    // One preheat of the player library index when any input carries ABC tags; SWFs without
    // them never build a SWF-local index.
    if scan_stats.iter().any(|(n, _)| *n > 0) {
        crate::abc::decomp::index::player_global();
    }

    // Plan the sharded SWFs in parallel: index, pack list, serial paths. A SWF whose ABCs can
    // not be proven order-independent falls back to the whole-SWF path.
    let eligible_n = eligible.len();
    let planned: Vec<(usize, Result<Arc<Prepared>, PrescanItem>)> = if eligible.is_empty() {
        Vec::new()
    } else {
        pool.install(|| eligible.into_par_iter().map(|(i, item)| (i, prepare(item, deobfuscate))).collect())
    };

    // One flat queue of whole-SWF and pack tasks, longest first.
    enum Task {
        Whole(usize, PrescanItem, u64),
        /// `with_as2`: the SWF's heaviest chunk also renders its AS1/2 scripts, so the merge
        /// does not wait for a separate zero-weight task behind every weighted task.
        Packs(usize, Arc<Prepared>, Vec<PackPlan>, u64, bool),
    }
    impl Task {
        fn weight(&self) -> u64 {
            match self {
                Task::Whole(_, _, w) | Task::Packs(_, _, _, w, _) => *w,
            }
        }
    }
    let mut tasks: Vec<Task> = whole
        .into_iter()
        .map(|(i, item)| {
            let w = item.weight();
            Task::Whole(i, item, w)
        })
        .collect();
    let mut shard_counts: Vec<(usize, usize)> = Vec::new();
    for (i, r) in planned {
        match r {
            Err(item) => {
                let w = item.weight();
                tasks.push(Task::Whole(i, item, w));
            }
            Ok(p) => {
                let mut order: Vec<usize> = (0..p.packs.len()).collect();
                order.sort_by(|&a, &b| p.packs[b].weight.cmp(&p.packs[a].weight));
                let chunks = order.len().div_ceil(PACKS_PER_MICRO_BATCH);
                shard_counts.push((i, chunks));
                for (n, chunk) in order.chunks(PACKS_PER_MICRO_BATCH).enumerate() {
                    let w: u64 = chunk.iter().map(|&k| p.packs[k].weight).sum();
                    tasks.push(Task::Packs(i, p.clone(), chunk.iter().map(|&k| p.packs[k].clone()).collect(), w, n == 0));
                }
            }
        }
    }
    tasks.sort_by(|a, b| b.weight().cmp(&a.weight()));

    let export_started = Instant::now();
    // Every worker of the pool runs this loop and takes the heaviest remaining task; the
    // queue lock only guards `next()`, never the export or the result report. The worker that
    // finishes a sharded SWF's last task merges its outputs to disk, so nothing waits for a
    // serial merge on the caller thread.
    let queue = Mutex::new(tasks.into_iter());
    let mut merges: Vec<Option<ShardMerge>> = (0..inputs.len()).map(|_| None).collect();
    for (i, chunks) in shard_counts {
        merges[i] = Some(ShardMerge { remaining: chunks, outs: Vec::new(), method_bodies: scan_stats[i].0, bytecode_bytes: scan_stats[i].1 });
    }
    let merges = Mutex::new(merges);
    pool.broadcast(|_| {
        loop {
            let Some(t) = queue.lock().expect("batch queue").next() else { break };
            match t {
                Task::Whole(i, item, _) => {
                    let (method_bodies, bytecode_bytes) = (item.method_bodies, item.bytecode_bytes);
                    let outcome = export_one(item, &inputs[i].key, output_root, deobfuscate);
                    let elapsed = prescan_started.elapsed();
                    results.lock().expect("batch results")[i] = Some(BatchItemResult { method_bodies, bytecode_bytes, elapsed, outcome });
                }
                Task::Packs(i, prepared, chunk, _, with_as2) => {
                    let mut outs = render_packs(&prepared, &chunk, deobfuscate);
                    if with_as2 {
                        // The AS1/2 scripts merge last (`usize::MAX`); rendering them on the
                        // heaviest chunk keeps them off the SWF's completion tail.
                        outs.extend(render_as2(&prepared, deobfuscate).into_iter().map(|(path, text)| (usize::MAX, path, text)));
                    }
                    record_task(i, outs, &merges, &results, inputs, output_root, prescan_started);
                }
            }
        }
    });
    let export = export_started.elapsed();

    BatchStats { prescan, export, wall: wall.elapsed(), results: results.into_inner().expect("batch results").into_iter().flatten().collect() }
}

/// The collected outputs of one sharded SWF, waiting for its last task to merge them.
struct ShardMerge {
    remaining: usize,
    /// (serial pack order, path, text); the AS2 scripts carry `usize::MAX` and stay last.
    outs: Vec<(usize, String, String)>,
    method_bodies: usize,
    bytecode_bytes: u64,
}

/// Records one finished task's outputs; the worker that completes a SWF's last task takes the
/// collected outputs and writes them, in serial order, while the other workers move on to
/// other SWFs.
fn record_task(i: usize, outs: Vec<(usize, String, String)>, merges: &Mutex<Vec<Option<ShardMerge>>>, results: &Mutex<Vec<Option<BatchItemResult>>>, inputs: &[BatchInput], output_root: &Path, prescan_started: Instant) {
    let taken = {
        let mut guard = merges.lock().expect("batch merge");
        let Some(m) = guard[i].as_mut() else { return };
        m.outs.extend(outs);
        m.remaining -= 1;
        (m.remaining == 0).then(|| std::mem::take(&mut m.outs))
    };
    let Some(mut outs) = taken else { return };
    // The lock is released: the merge writes in the serial pack order, so directory creation
    // (and its case on case-insensitive file systems) matches the serial export exactly.
    outs.sort_by_key(|(order, _, _)| *order);
    let target = output_root.join(&inputs[i].key);
    precreate_script_dirs(&target, &outs);
    let (mut files, mut errors) = (0usize, Vec::new());
    for (_, path, text) in &outs {
        match write_exported(&target, Kind::Scripts.dir(), path, text.as_bytes()) {
            Ok(()) => files += 1,
            Err(e) => errors.push(e),
        }
    }
    let (method_bodies, bytecode_bytes) = {
        let guard = merges.lock().expect("batch merge");
        let m = guard[i].as_ref().expect("shard merge");
        (m.method_bodies, m.bytecode_bytes)
    };
    let elapsed = prescan_started.elapsed();
    results.lock().expect("batch results")[i] = Some(BatchItemResult { method_bodies, bytecode_bytes, elapsed, outcome: Ok(BatchOutcome { files, errors }) });
}

/// Exports one unsharded SWF into `<output_root>/<key>/` along the serial exporter's path.
fn export_one(item: PrescanItem, key: &str, output_root: &Path, deobfuscate: bool) -> Result<BatchOutcome, String> {
    let target = output_root.join(key);
    let exporter = Exporter::with_parsed(&item.swf, item.abcs, deobfuscate);
    let (written, errors) = exporter.write_all(&target, &[Kind::Scripts], Options::default());
    Ok(BatchOutcome { files: written.len(), errors })
}

/// Builds the shared owner of one eligible SWF: index, immutable context pieces and the pack
/// plan with serial-order paths. `Err` hands the item back to the whole-SWF serial path when
/// any ABC can not be proven order-independent.
fn prepare(item: PrescanItem, deobfuscate: bool) -> Result<Arc<Prepared>, PrescanItem> {
    let index = crate::abc::decomp::index_for(&item.abcs.iter().map(|(_, a)| a).collect::<Vec<_>>());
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
            for pack in script::packs(&ctx, script) {
                let mut name = format!("script_{script}");
                let mut package: Vec<String> = Vec::new();
                for &t in &pack.traits {
                    let tn = abc.scripts[script].traits[t].name;
                    let k = ctx.names().simple_ns_kind(tn);
                    if k == ns_kind::PACKAGE || k == ns_kind::PACKAGE_INTERNAL {
                        name = ctx.names().name(tn, &[], false, true);
                        let pkg = ctx.names().simple_ns_name(tn).unwrap_or_default();
                        package = pkg.printable(&ctx.ids).split('.').filter(|p| !p.is_empty()).map(crate::names::make_file_name).collect::<Vec<_>>();
                    }
                }
                package.push(format!("{}.as", crate::names::make_file_name(&name)));
                let path = unique_pack_path(package.join("/"), ".as", &mut used);
                let weight = pack_weight(abc, script, &pack.traits);
                packs.push(PackPlan { order: packs.len(), abc: ai, script, traits: pack.traits, is_simple: pack.is_simple, path, weight });
            }
        }
    }
    Ok(Arc::new(Prepared { swf: item.swf, abcs: item.abcs, index, swf_ctx, embeds, ctxs, packs, method_bodies: item.method_bodies, bytecode_bytes: item.bytecode_bytes }))
}

/// Renders one micro-batch of packs with one context per ABC involved, each output tagged
/// with its serial order.
fn render_packs(prepared: &Prepared, chunk: &[PackPlan], deobfuscate: bool) -> Vec<(usize, String, String)> {
    let mut ctxs: HashMap<usize, Ctx<'_>> = HashMap::new();
    chunk
        .iter()
        .map(|p| {
            let ctx = ctxs.entry(p.abc).or_insert_with(|| pack_ctx(&prepared.abcs[p.abc].1, &prepared.ctxs[p.abc], &prepared.index, &prepared.swf_ctx, &prepared.embeds, deobfuscate));
            let pack = Pack { script: p.script, traits: p.traits.clone(), is_simple: p.is_simple };
            let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| script::pack_source(ctx, &pack))).unwrap_or_else(|_| "/*\r\n * Decompilation error\r\n */\r\n".into());
            (p.order, p.path.clone(), text)
        })
        .collect()
}

/// Renders the AS1/2 scripts of a sharded SWF; runs after the packs in the merge, so a
/// colliding path keeps the last written value.
fn render_as2(prepared: &Prepared, deobfuscate: bool) -> Vec<(String, String)> {
    let exporter = Exporter::new(&prepared.swf);
    exporter.set_deobfuscate(deobfuscate);
    exporter.export_as2_scripts(false).into_iter().map(|(_, f)| (f.name, String::from_utf8_lossy(&f.data).into_owned())).collect()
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
fn abc_shard_safe(abc: &Abc, custom_ns: &HashMap<String, Dotted>) -> bool {
    let mut stems: Vec<(String, String)> = Vec::new();
    let mut check = |s: &str| {
        for c in [s, strip_api_mark(s)] {
            for part in c.split('.') {
                if allocates_ident(part) {
                    let raw = part.to_string();
                    if !stems.iter().any(|(r, _)| *r == raw) {
                        stems.push((raw, embed_stem(part).expect("allocates_ident implies an embed stem")));
                    }
                }
            }
        }
    };
    for s in &abc.constants.strings {
        check(s);
    }
    for d in custom_ns.values() {
        for p in &d.0 {
            check(&p.name);
        }
    }
    if stems.is_empty() {
        return true;
    }
    stems.iter().all(|(_, stem)| is_valid_name(stem)) && (1..stems.len()).all(|i| stems[..i].iter().all(|(_, s)| *s != stems[i].1))
}

/// Reachable method bodies of a pack: the script initializer, the pack's trait methods and
/// the initializers plus member methods of its classes. Bodies of nested functions inside
/// method bodies are secondary weight and omitted.
fn pack_weight(abc: &Abc, script: usize, traits: &[usize]) -> u64 {
    let (mut n, mut bytes) = (0u64, 0u64);
    let mut methods = vec![abc.scripts[script].init];
    for &t in traits {
        match &abc.scripts[script].traits[t].data {
            crate::abc::TraitData::Method { method, .. } | crate::abc::TraitData::Getter { method, .. } | crate::abc::TraitData::Setter { method, .. } => methods.push(*method),
            crate::abc::TraitData::Class { class, .. } => {
                let class = *class;
                methods.push(abc.instances[class].iinit);
                methods.push(abc.classes[class].cinit);
                for t2 in abc.instances[class].traits.iter().chain(&abc.classes[class].traits) {
                    if let crate::abc::TraitData::Method { method, .. } | crate::abc::TraitData::Getter { method, .. } | crate::abc::TraitData::Setter { method, .. } = &t2.data {
                        methods.push(*method);
                    }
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
}#[cfg(test)]
mod shard_tests {
    use super::*;
    use crate::abc::pool::{mn, ns, str_id};
    use crate::abc::{Class, Instance, MethodBody, MethodInfo, Multiname, Script, Trait, TraitData};
    use super::parse_abc_tags;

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
        let item = PrescanItem { swf, abcs, method_bodies: bodies, bytecode_bytes: 1000 };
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
        let item = PrescanItem { swf, abcs, method_bodies: bodies, bytecode_bytes: 1000 };
        assert!(prepare(item, false).is_err(), "an ambiguous ABC keeps the whole SWF serial");
    }
}

/// Creates the script directories of a sharded SWF in the serial pack order, so the
/// spelling each directory keeps on a case-insensitive file system is the one the serial
/// export creates first, no matter which micro-batch finishes first.
fn precreate_script_dirs(target: &Path, outs: &[(usize, String, String)]) {
    if outs.is_empty() {
        return;
    }
    let scripts_dir = target.join(Kind::Scripts.dir());
    let _ = std::fs::create_dir_all(&scripts_dir);
    // Exact-case dedupe: a case-sensitive file system gets both spellings, a case-insensitive
    // one keeps the first.
    let mut seen: HashSet<&str> = HashSet::new();
    for (_, p, _) in outs {
        if let Some((parent, _)) = p.rsplit_once('/') {
            if seen.insert(parent) {
                let _ = std::fs::create_dir_all(scripts_dir.join(parent));
            }
        }
    }
}
