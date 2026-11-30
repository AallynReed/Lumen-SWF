//! Batch script export: prescanned, LPT-scheduled export of many SWFs on one pool of
//! large-stack workers.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rayon::prelude::*;

use super::{Exporter, Kind, Options};
use crate::abc::decomp::pool::BigStackPool;
use crate::abc::Abc;
use crate::Swf;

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
    /// Wall clock of the scheduled export phase.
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
    /// The export weight: a SWF with more bytecode is scheduled first.
    fn weight(&self) -> u64 {
        self.method_bodies as u64 + self.bytecode_bytes
    }
}

enum Prescan {
    Ok(PrescanItem),
    Failed(String, Duration),
}

/// Exports the scripts of every input into `output_root/<key>/scripts/...` on the pool's
/// large-stack workers.
///
/// The prescan reads and parses each SWF in parallel and weights it by its bytecode; the
/// export phase takes tasks longest-weight-first, so every worker holds one heavy SWF at a
/// time. Per-SWF failures do not stop the batch: they are collected in `results`, and the
/// caller decides the exit code.
pub fn batch(pool: &BigStackPool, inputs: &[BatchInput], output_root: &Path, deobfuscate: bool) -> BatchStats {
    let wall = Instant::now();
    let prescan_started = Instant::now();

    // The prescan only reads and parses: the type index and the SWF context are built by the
    // exporting worker.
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
                let abcs = super::parse_abc_tags(&swf);
                let (method_bodies, bytecode_bytes) = abcs
                    .iter()
                    .fold((0usize, 0u64), |(n, b), (_, a)| (n + a.bodies.len(), b + a.bodies.iter().map(|body| body.code.len() as u64).sum::<u64>()));
                Prescan::Ok(PrescanItem { swf, abcs, method_bodies, bytecode_bytes })
            })
            .collect()
    });
    let prescan = prescan_started.elapsed();

    let mut scheduled: Vec<(usize, PrescanItem)> = Vec::new();
    let mut results: Mutex<Vec<Option<BatchItemResult>>> = Mutex::new((0..inputs.len()).map(|_| None).collect());
    for (i, item) in scanned.into_iter().enumerate() {
        match item {
            Prescan::Ok(parsed) => scheduled.push((i, parsed)),
            Prescan::Failed(e, elapsed) => results.lock().expect("batch results")[i] = Some(BatchItemResult { method_bodies: 0, bytecode_bytes: 0, elapsed, outcome: Err(e) }),
        }
    }
    scheduled.sort_by(|a, b| b.1.weight().cmp(&a.1.weight()).then(a.0.cmp(&b.0)));

    // One preheat of the player library index when any input carries ABC tags; SWFs without
    // them never build a SWF-local index.
    if scheduled.iter().any(|(_, it)| !it.abcs.is_empty()) {
        crate::abc::decomp::index::player_global();
    }

    let export_started = Instant::now();
    // Every worker of the pool runs this loop and takes the heaviest remaining task; the
    // queue lock only guards `next()`, never the export or the result report.
    let queue = Mutex::new(scheduled.into_iter());
    pool.broadcast(|_| {
        loop {
            let Some((i, item)) = queue.lock().expect("batch queue").next() else { break };
            let (method_bodies, bytecode_bytes) = (item.method_bodies, item.bytecode_bytes);
            let outcome = export_one(item, &inputs[i].key, output_root, deobfuscate);
            let elapsed = prescan_started.elapsed();
            results.lock().expect("batch results")[i] = Some(BatchItemResult { method_bodies, bytecode_bytes, elapsed, outcome });
        }
    });
    let export = export_started.elapsed();

    BatchStats { prescan, export, wall: wall.elapsed(), results: results.into_inner().expect("batch results").into_iter().flatten().collect() }
}

/// Exports one SWF into `<output_root>/<key>/` along the serial exporter's script path.
fn export_one(item: PrescanItem, key: &str, output_root: &Path, deobfuscate: bool) -> Result<BatchOutcome, String> {
    let target = output_root.join(key);
    let exporter = Exporter::with_parsed(&item.swf, item.abcs, deobfuscate);
    let (written, errors) = exporter.write_all(&target, &[Kind::Scripts], Options::default());
    Ok(BatchOutcome { files: written.len(), errors })
}
