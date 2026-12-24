//! Visual PNG diff rendering and filesystem-safe stem helpers for changed bitmap assets.
//!
//! Everything here is pure computation; the diff library never touches the filesystem.

use std::io::Cursor;

use image::{ImageFormat, RgbaImage};
use rayon::prelude::*;

use crate::abc::decomp::BigStackPool;
use crate::export::image as bitmap;
use crate::export::Kind;
use crate::tags::code;
use crate::{Result, Swf, Tag};

use super::image::{companion_source, read_for_diff_with_companion};
use super::{AssetChange, DiffReport, VisualDiff};

/// Default visual export runs serially. Parallel encoding requires an explicit worker count or pool.
pub const DEFAULT_VISUAL_CONCURRENCY: usize = 1;

/// Default batch pixel budget shared by [`render_visual_diffs`] and the `with_threads`
/// wrappers. Counts decoded pixels from both sides of every rendered pair (each pixel is
/// four RGBA bytes), so a batch cannot accumulate several multi-megapixel images into
/// GiB-scale buffers.
pub const DEFAULT_VISUAL_PIXEL_BUDGET: u64 = 128 * 1024 * 1024;

/// Default batch output budget: total encoded PNG bytes retained in a returned `Vec`.
pub const DEFAULT_VISUAL_OUTPUT_BUDGET: usize = 256 * 1024 * 1024;

/// How a visual batch handles work that would exceed [`VisualRenderLimits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualBudgetPolicy {
    /// Fail before decoding when the batch pixel budget is exceeded, or as soon as a pair's
    /// encoded PNGs would push the output past the remaining budget.
    Error,
    /// Skip pairs that do not fit the remaining pixel or output budget, in report order,
    /// and keep rendering later pairs that still fit.
    Skip,
}

/// Bounds for one visual diff batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualRenderLimits {
    /// Maximum total pixels decoded across both sides of all rendered pairs.
    pub max_total_pixels: u64,
    /// Maximum total encoded PNG bytes kept in the returned `Vec`.
    pub max_total_output_bytes: usize,
    /// Whether exceeding either budget returns an error or skips the offending pair.
    pub budget_policy: VisualBudgetPolicy,
}

impl VisualRenderLimits {
    /// No batch pixel or output limit; the budget policy remains [`VisualBudgetPolicy::Error`].
    pub const fn unlimited() -> Self {
        Self {
            max_total_pixels: u64::MAX,
            max_total_output_bytes: usize::MAX,
            budget_policy: VisualBudgetPolicy::Error,
        }
    }

    /// Same numeric budgets as [`Default`], with [`VisualBudgetPolicy::Skip`].
    pub const fn skip_default() -> Self {
        Self {
            max_total_pixels: DEFAULT_VISUAL_PIXEL_BUDGET,
            max_total_output_bytes: DEFAULT_VISUAL_OUTPUT_BUDGET,
            budget_policy: VisualBudgetPolicy::Skip,
        }
    }

    /// Replaces the budget violation policy.
    pub fn with_budget_policy(mut self, budget_policy: VisualBudgetPolicy) -> Self {
        self.budget_policy = budget_policy;
        self
    }
}

impl Default for VisualRenderLimits {
    fn default() -> Self {
        Self {
            max_total_pixels: DEFAULT_VISUAL_PIXEL_BUDGET,
            max_total_output_bytes: DEFAULT_VISUAL_OUTPUT_BUDGET,
            budget_policy: VisualBudgetPolicy::Error,
        }
    }
}

/// The PNG pairs for every paired image whose decoded pixels are available. Assets whose
/// payload cannot be found or decoded are skipped: this is presentation output, not part
/// of the diff verdict. Tags are indexed once per side instead of one walk per image.
///
/// Returns every pair in report order and keeps all encoded PNGs in memory for the whole
/// batch. It renders sequentially and without limits, so no pair is left out. Use
/// [`render_visual_diffs_with_limits`], [`render_visual_diffs_with_pool`], or
/// [`render_visual_diffs_with_threads`] for a different concurrency or a budget. For large
/// exports without accumulation, use [`try_for_each_visual_diff`].
pub fn render_visual_diffs(old: &Swf, new: &Swf, report: &DiffReport) -> Vec<VisualDiff> {
    let limits = VisualRenderLimits::unlimited();
    let hooks = noop_hooks();
    render_visual_diffs_global(
        old,
        new,
        report,
        DEFAULT_VISUAL_CONCURRENCY,
        &limits,
        &hooks,
    )
    .expect("unlimited visual rendering cannot exceed its budget")
}

/// Like [`render_visual_diffs`], but returns a [`Result`] so budget violations can be
/// reported as errors according to `limits.budget_policy`.
///
/// `concurrency <= 1` renders sequentially on the calling thread; `concurrency > 1` runs at
/// most `concurrency` pairs at once on the global Rayon pool. The cap is scoped to this call
/// and never resizes or drains the global pool.
pub fn render_visual_diffs_with_limits(
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    concurrency: usize,
    limits: &VisualRenderLimits,
) -> Result<Vec<VisualDiff>> {
    let hooks = noop_hooks();
    render_visual_diffs_global(old, new, report, concurrency, limits, &hooks)
}

/// Streams changed image pairs to `on_visual` one at a time in report order, without
/// accumulating the whole batch of PNGs.
///
/// This runs
/// sequentially on the calling thread. Each side's decoded RGBA buffer is dropped as soon as
/// its PNG is encoded. The callback owns the pair and can release it before the next decode.
/// Because only one pair exists at a time, this path is not subject to the batch pixel or
/// output budgets.
///
/// Assets whose payload cannot be found or decoded (or encoded as PNG) are skipped exactly
/// like the `Vec` APIs and do not produce an error. A failure returned by `on_visual` stops
/// iteration immediately and is returned unchanged; pairs already delivered to the callback
/// are not rolled back. After an error, no later pair is decoded or delivered.
pub fn try_for_each_visual_diff<F>(
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    mut on_visual: F,
) -> Result<()>
where
    F: FnMut(VisualDiff) -> Result<()>,
{
    let (old_tables, new_tables, isolated, jobs) = collect_visual_jobs(old, new, report);
    for job in jobs {
        if let Some(visual) = render_one_visual(
            old,
            new,
            old_tables,
            new_tables,
            isolated,
            job.key,
            job.old_tag,
            job.new_tag,
        ) {
            on_visual(visual)?;
        }
    }
    Ok(())
}

/// Like [`render_visual_diffs`], but bounds PNG encoding concurrency to `threads`:
/// - `threads <= 1` runs strictly sequentially on the current thread without touching any
///   Rayon thread pool.
/// - `threads > 1` runs multi-image encoding inside a dedicated bounded Rayon pool of at most
///   `threads` workers instead of the global pool.
///
/// Uses [`VisualRenderLimits::default`] (budget violations are errors); use
/// [`render_visual_diffs_with_threads_and_limits`] for explicit budgets or
/// [`render_visual_diffs_with_pool`] to reuse a caller-owned pool across calls.
pub fn render_visual_diffs_with_threads(
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    threads: usize,
) -> Result<Vec<VisualDiff>> {
    render_visual_diffs_with_threads_and_limits(
        old,
        new,
        report,
        threads,
        &VisualRenderLimits::default(),
    )
}

/// Budgeted variant of [`render_visual_diffs_with_threads`]. `threads` is both the
/// concurrency cap and the dedicated pool width; `limits.budget_policy` chooses whether a
/// budget overrun is an error or a skip. Output order and unavailable-image skip semantics
/// match the other APIs.
pub fn render_visual_diffs_with_threads_and_limits(
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    threads: usize,
    limits: &VisualRenderLimits,
) -> Result<Vec<VisualDiff>> {
    let hooks = noop_hooks();
    render_visual_diffs_with_threads_hooked(old, new, report, threads, limits, &hooks)
}

/// Renders on a caller-owned [`BigStackPool`] so one pool can be reused across visual diff
/// runs (for example one pool driven by `--threads`) instead of building a fresh Rayon pool
/// per call.
///
/// `concurrency == 0` inherits the pool's worker count; `concurrency <= 1` renders
/// sequentially on the current thread. When there is more than one job and the effective
/// concurrency is greater than one, the batch installs into `pool` and runs at most that
/// many pairs at a time, further bounded by the pool's worker count. Pixel and output
/// budgets are enforced according to `limits.budget_policy`.
pub fn render_visual_diffs_with_pool(
    pool: &BigStackPool,
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    concurrency: usize,
    limits: &VisualRenderLimits,
) -> Result<Vec<VisualDiff>> {
    let hooks = noop_hooks();
    render_visual_diffs_with_pool_hooked(pool, old, new, report, concurrency, limits, &hooks)
}

struct VisualJobHooks<'h> {
    on_start: &'h (dyn Fn() + Sync),
    on_end: &'h (dyn Fn() + Sync),
}

fn noop_hook() {}

fn noop_hooks() -> VisualJobHooks<'static> {
    VisualJobHooks {
        on_start: &noop_hook,
        on_end: &noop_hook,
    }
}

fn render_visual_diffs_global(
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    concurrency: usize,
    limits: &VisualRenderLimits,
    hooks: &VisualJobHooks<'_>,
) -> Result<Vec<VisualDiff>> {
    let prepared = prepare_visual_jobs(old, new, report, limits)?;
    render_prepared_jobs(
        old,
        new,
        prepared.old_tables,
        prepared.new_tables,
        prepared.isolated,
        &prepared.jobs,
        concurrency,
        limits,
        hooks,
    )
}

fn render_visual_diffs_with_threads_hooked(
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    threads: usize,
    limits: &VisualRenderLimits,
    hooks: &VisualJobHooks<'_>,
) -> Result<Vec<VisualDiff>> {
    let prepared = prepare_visual_jobs(old, new, report, limits)?;
    if threads <= 1 || prepared.jobs.len() <= 1 {
        return render_prepared_jobs(
            old,
            new,
            prepared.old_tables,
            prepared.new_tables,
            prepared.isolated,
            &prepared.jobs,
            1,
            limits,
            hooks,
        );
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.min(prepared.jobs.len()))
        .thread_name(|i| format!("lumen-visual-{i}"))
        .build()
        .map_err(|e| {
            crate::Error::Other(format!("failed to build visual diff thread pool: {e}"))
        })?;
    pool.install(|| {
        render_prepared_jobs(
            old,
            new,
            prepared.old_tables,
            prepared.new_tables,
            prepared.isolated,
            &prepared.jobs,
            threads,
            limits,
            hooks,
        )
    })
}

fn render_visual_diffs_with_pool_hooked(
    pool: &BigStackPool,
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    concurrency: usize,
    limits: &VisualRenderLimits,
    hooks: &VisualJobHooks<'_>,
) -> Result<Vec<VisualDiff>> {
    let prepared = prepare_visual_jobs(old, new, report, limits)?;
    let requested = if concurrency == 0 {
        pool.threads()
    } else {
        concurrency
    };
    let effective = requested.min(pool.threads());
    if effective <= 1 || prepared.jobs.len() <= 1 {
        return render_prepared_jobs(
            old,
            new,
            prepared.old_tables,
            prepared.new_tables,
            prepared.isolated,
            &prepared.jobs,
            1,
            limits,
            hooks,
        );
    }
    pool.install(|| {
        render_prepared_jobs(
            old,
            new,
            prepared.old_tables,
            prepared.new_tables,
            prepared.isolated,
            &prepared.jobs,
            effective,
            limits,
            hooks,
        )
    })
}

struct PreparedVisualJobs<'a> {
    old_tables: Option<&'a [u8]>,
    new_tables: Option<&'a [u8]>,
    isolated: bool,
    jobs: Vec<VisualJob<'a>>,
}

fn prepare_visual_jobs<'a>(
    old: &'a Swf,
    new: &'a Swf,
    report: &'a DiffReport,
    limits: &VisualRenderLimits,
) -> Result<PreparedVisualJobs<'a>> {
    let (old_tables, new_tables, isolated, jobs) = collect_visual_jobs(old, new, report);
    let jobs = match limits.budget_policy {
        VisualBudgetPolicy::Error => {
            let total = jobs
                .iter()
                .fold(0u64, |sum, job| sum.saturating_add(job.pixels));
            if total > limits.max_total_pixels {
                return Err(crate::Error::Other(format!(
                    "visual diff pixel budget exceeded: {} pairs need {total} pixels, budget is {}",
                    jobs.len(),
                    limits.max_total_pixels
                )));
            }
            jobs
        }
        VisualBudgetPolicy::Skip => {
            let mut remaining = limits.max_total_pixels;
            let mut kept = Vec::with_capacity(jobs.len());
            for job in jobs {
                if job.pixels <= remaining {
                    remaining -= job.pixels;
                    kept.push(job);
                }
            }
            kept
        }
    };
    Ok(PreparedVisualJobs {
        old_tables,
        new_tables,
        isolated,
        jobs,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_prepared_jobs<'a>(
    old: &'a Swf,
    new: &'a Swf,
    old_tables: Option<&'a [u8]>,
    new_tables: Option<&'a [u8]>,
    isolated: bool,
    jobs: &[VisualJob<'a>],
    concurrency: usize,
    limits: &VisualRenderLimits,
    hooks: &VisualJobHooks<'_>,
) -> Result<Vec<VisualDiff>> {
    let render = |job: &VisualJob<'a>| {
        (hooks.on_start)();
        let visual = render_one_visual(
            old,
            new,
            old_tables,
            new_tables,
            isolated,
            job.key,
            job.old_tag,
            job.new_tag,
        );
        (hooks.on_end)();
        visual
    };
    let chunk_size = concurrency.max(1);
    let mut visuals = Vec::new();
    let mut remaining_output = limits.max_total_output_bytes;
    for batch in jobs.chunks(chunk_size) {
        let rendered: Vec<Option<VisualDiff>> = if chunk_size <= 1 || batch.len() <= 1 {
            batch.iter().map(&render).collect()
        } else {
            batch.par_iter().map(&render).collect()
        };
        for visual in rendered.into_iter().flatten() {
            let bytes = visual.old_png.len().saturating_add(visual.new_png.len());
            if bytes > remaining_output {
                match limits.budget_policy {
                    VisualBudgetPolicy::Error => {
                        return Err(crate::Error::Other(format!(
                            "visual output budget exceeded: pair `{}` needs {bytes} PNG bytes, only {remaining_output} of {} bytes remain",
                            visual.key, limits.max_total_output_bytes
                        )));
                    }
                    VisualBudgetPolicy::Skip => continue,
                }
            }
            remaining_output -= bytes;
            visuals.push(visual);
        }
    }
    Ok(visuals)
}

struct VisualJob<'a> {
    key: &'a str,
    old_tag: &'a Tag,
    new_tag: &'a Tag,
    pixels: u64,
}

fn collect_visual_jobs<'a>(
    old: &'a Swf,
    new: &'a Swf,
    report: &'a DiffReport,
) -> (Option<&'a [u8]>, Option<&'a [u8]>, bool, Vec<VisualJob<'a>>) {
    let old_tables = jpeg_tables(old);
    let new_tables = jpeg_tables(new);
    let isolated = old.has_iggy_companions() || new.has_iggy_companions();
    // One walk per side builds the id -> tag index for every changed image; `swf.walk` visits
    // the whole tag tree, so doing it per image costs O(images * tags).
    let mut old_index: std::collections::BTreeMap<u16, &Tag> = std::collections::BTreeMap::new();
    let mut new_index: std::collections::BTreeMap<u16, &Tag> = std::collections::BTreeMap::new();
    old.walk(|_, tag| {
        if let Some(id) = tag.character_id() {
            if bitmap::is_image(tag.code) {
                old_index.entry(id).or_insert(tag);
            }
        }
    });
    new.walk(|_, tag| {
        if let Some(id) = tag.character_id() {
            if bitmap::is_image(tag.code) {
                new_index.entry(id).or_insert(tag);
            }
        }
    });
    let jobs: Vec<_> = report
        .assets
        .iter()
        .filter_map(|asset| {
            let AssetChange::Modified {
                old_id: Some(old_id),
                new_id: Some(new_id),
                image: Some(image),
                ..
            } = &asset.change
            else {
                return None;
            };
            if asset.kind != Kind::Images {
                return None;
            }
            // A pure re-encode has no visual change worth two PNGs: the report already
            // records `pixel_equal`, so the export stays for genuinely different pixels or
            // dimensions. Without a decoded comparison there is no image pair to export.
            if image.pixel_equal {
                return None;
            }
            let (Some(old_tag), Some(new_tag)) = (old_index.get(old_id), new_index.get(new_id))
            else {
                return None;
            };
            // Budget against the decoded comparison dimensions already present in the report,
            // so an over-budget batch is rejected or skipped before allocating RGBA buffers.
            let pixels = u64::from(image.old_dimensions.0)
                .saturating_mul(u64::from(image.old_dimensions.1))
                .saturating_add(
                    u64::from(image.new_dimensions.0)
                        .saturating_mul(u64::from(image.new_dimensions.1)),
                );
            Some(VisualJob {
                key: asset.key.as_str(),
                old_tag: *old_tag,
                new_tag: *new_tag,
                pixels,
            })
        })
        .collect();
    (old_tables, new_tables, isolated, jobs)
}

#[allow(clippy::too_many_arguments)]
fn render_one_visual(
    old: &Swf,
    new: &Swf,
    old_tables: Option<&[u8]>,
    new_tables: Option<&[u8]>,
    isolated: bool,
    key: &str,
    old_tag: &Tag,
    new_tag: &Tag,
) -> Option<VisualDiff> {
    // Drop each decoded RGBA buffer before decoding the other side.
    let render_side = |swf: &Swf, tag: &Tag, tables: Option<&[u8]>| {
        let companion = companion_source(swf, tag, isolated);
        let image = read_for_diff_with_companion(tag, tables, companion).ok()?;
        encode_png(&image)
    };
    Some(VisualDiff {
        old_png: render_side(old, old_tag, old_tables)?,
        new_png: render_side(new, new_tag, new_tables)?,
        key: key.to_owned(),
    })
}

fn jpeg_tables(swf: &Swf) -> Option<&[u8]> {
    swf.timeline
        .tags
        .iter()
        .find(|tag| tag.code == code::JPEG_TABLES)
        .map(|tag| tag.body.as_slice())
}

fn encode_png(image: &RgbaImage) -> Option<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// The stem one asset uses for its PNG pair: the sanitized key, or — when an earlier asset
/// already claimed it — the same sanitized key with the smallest free `_<n>` tail. Control
/// characters are dropped rather than folded into a name, and the stem keeps at least one
/// real character so it never becomes `.` / `..` or an empty name. `used` is compared
/// case-insensitively and with trailing dots and spaces stripped: `Foo` and `foo` are one file
/// on Windows and macOS, and Win32 silently strips a trailing `.`/space before writing, so
/// `img`, `img.` and `img ` are one file there as well. Comparing the key the stem actually
/// occupies on disk — not its spelling — keeps two distinct keys from resolving to one file,
/// while the returned stem keeps its own spelling.
pub fn unique_visual_stem(key: &str, used: &mut std::collections::BTreeSet<String>) -> String {
    let base = visual_stem(key);
    let mut stem = base.clone();
    let mut ordinal = 1u64;
    while !used.insert(visual_stem_dedup_key(&stem)) {
        ordinal += 1;
        stem = format!("{base}_{ordinal}");
    }
    stem
}

/// The comparison key one stem occupies on disk: case-insensitive volumes fold Unicode case
/// and Win32 strips trailing dots and spaces, so `img`, `img.` and `img ` are one file there.
fn visual_stem_dedup_key(stem: &str) -> String {
    stem.trim_end_matches(['.', ' ']).to_lowercase()
}

/// A filesystem-safe ASCII stem for an asset key: `Assets_0` stays as-is, `images:149` becomes
/// `images_149`, and every reserved character folds the same way. Non-ASCII characters are
/// hex-escaped (`_uXXXX_`) so Unicode case-folding (`Ä`/`ä`) and NFC/NFD normalization
/// differences (`é` vs `e\u{0301}`) can never collide on NTFS/APFS/HFS+ volumes. Control
/// characters and the reserved-file names `.` / `..` have no useful spelling, so they are
/// dropped to `_` and backstopped by a leading `_` rather than left to produce an invalid file
/// name. Windows device names (`CON`, `NUL`, `COM1`, …) are reserved in any casing, so they get
/// a leading `_` too.
pub fn visual_stem(key: &str) -> String {
    let mut stem = String::with_capacity(key.len());
    for c in key.chars() {
        match c {
            ':' | '/' | '\\' | '*' | '?' | '<' | '>' | '|' | '"' => stem.push('_'),
            c if c.is_control() => stem.push('_'),
            c if !c.is_ascii() => {
                use std::fmt::Write;
                let _ = write!(stem, "_u{:04x}_", c as u32);
            }
            c => stem.push(c),
        }
    }
    if stem.is_empty() {
        stem.push('_');
    }
    if stem.chars().all(|c| matches!(c, '.' | ' '))
        || is_reserved_windows_name(&stem.to_ascii_uppercase())
    {
        // Dot/space-only names disappear or alias another name on Windows; an underscore keeps
        // those keys addressable. The check also covers device names with an extension.
        stem.insert(0, '_');
    }
    stem
}

/// `CON`, `NUL`, `COM1` and the like, with or without an extension; `c` is already uppercased.
pub fn is_reserved_windows_name(c: &str) -> bool {
    let stem = c.split('.').next().unwrap_or_default().trim_end();
    let port = |p: &str| {
        stem.strip_prefix(p).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    };
    matches!(stem, "CON" | "PRN" | "AUX" | "NUL") || port("COM") || port("LPT")
}

#[cfg(test)]
mod tests {
    use super::{
        render_visual_diffs, render_visual_diffs_with_limits, render_visual_diffs_with_pool,
        render_visual_diffs_with_pool_hooked, render_visual_diffs_with_threads,
        render_visual_diffs_with_threads_and_limits, render_visual_diffs_with_threads_hooked,
        try_for_each_visual_diff, unique_visual_stem, visual_stem, VisualBudgetPolicy,
        VisualJobHooks, VisualRenderLimits,
    };
    use crate::abc::decomp::BigStackPool;
    use crate::diff::diff_swfs;
    use crate::diff::{AssetChange, DiffOptions, DiffReport};
    use crate::export::Kind;
    use crate::tags::code;
    use crate::types::Rect;
    use crate::{Compression, SaveOptions, Swf, Tag};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn lossless2(id: u16, pixels: &[[u8; 4]], width: u16, height: u16) -> Tag {
        // DefineBitsLossless2 format 5: premultiplied ARGB rows, zlib compressed, behind the
        // character id the tag format stores as its first two bytes.
        let mut raw = Vec::with_capacity(pixels.len() * 4);
        for [r, g, b, a] in pixels {
            raw.extend_from_slice(&[*a, *r, *g, *b]);
        }
        lossless2_raw(id, &raw, width, height)
    }

    fn lossless2_raw(id: u16, raw: &[u8], width: u16, height: u16) -> Tag {
        let mut body = id.to_le_bytes().to_vec();
        body.push(5);
        body.extend_from_slice(&width.to_le_bytes());
        body.extend_from_slice(&height.to_le_bytes());
        body.extend_from_slice(&deflate(raw));
        Tag::new(code::DEFINE_BITS_LOSSLESS2, body)
    }

    fn deflate(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn solid_lossless2(id: u16, rgb: [u8; 3], width: u16, height: u16) -> Tag {
        let pixels = usize::from(width) * usize::from(height);
        let mut raw = Vec::with_capacity(pixels * 4);
        let [r, g, b] = rgb;
        for _ in 0..pixels {
            raw.extend_from_slice(&[255, r, g, b]);
        }
        lossless2_raw(id, &raw, width, height)
    }

    fn changed_images(dims: &[(u16, u16, u16)]) -> (Swf, Swf, DiffReport) {
        let old = movie(
            dims.iter()
                .map(|&(id, w, h)| solid_lossless2(id, [10, 0, 0], w, h))
                .collect(),
            24.0,
        );
        let new = movie(
            dims.iter()
                .map(|&(id, w, h)| solid_lossless2(id, [200, 0, 0], w, h))
                .collect(),
            24.0,
        );
        let report = run(&old, &new);
        (old, new, report)
    }

    fn movie(tags: Vec<Tag>, frame_rate: f32) -> Swf {
        let mut tags = tags;
        tags.extend([
            Tag::new(code::SHOW_FRAME, vec![]),
            Tag::new(code::END, vec![]),
        ]);
        let bytes = Swf::new(
            10,
            Rect {
                x_min: 0,
                x_max: 800,
                y_min: 0,
                y_max: 600,
            },
            frame_rate,
            100,
            tags,
        )
        .save(&SaveOptions {
            compression: Compression::None,
            encrypt: false,
        })
        .unwrap();
        Swf::parse(&bytes).unwrap()
    }

    fn run(old: &Swf, new: &Swf) -> DiffReport {
        diff_swfs(old, new, &DiffOptions::default()).unwrap()
    }

    #[test]
    fn visual_filenames_are_distinct_and_do_not_disappear_on_windows() {
        let mut used = std::collections::BTreeSet::new();
        assert_eq!(unique_visual_stem("images:1", &mut used), "images_1");
        assert_eq!(unique_visual_stem("images_1", &mut used), "images_1_2");
        for (key, expected) in [
            ("CON ", "_CON "),
            ("nul.", "_nul."),
            ("..", "_.."),
            ("  ", "_  "),
            ("___", "___"),
        ] {
            assert_eq!(visual_stem(key), expected, "key {key:?}");
        }
    }

    #[test]
    fn trailing_dots_and_spaces_cannot_make_two_stems_share_a_windows_file() {
        let normalized = |s: &str| s.trim_end_matches(['.', ' ']).to_ascii_lowercase();
        for keys in [
            &["img", "img."][..],
            &["img.", "img"],
            &["img", "img "],
            &["img ", "img"],
            &["_nul", "nul."],
            &["nul.", "_nul"],
            &["_", ".", ".."],
        ] {
            let mut used = std::collections::BTreeSet::new();
            let stems: Vec<String> = keys.iter().map(|k| unique_visual_stem(k, &mut used)).collect();
            let mut seen = std::collections::BTreeSet::new();
            for stem in &stems {
                assert!(
                    seen.insert(normalized(stem)),
                    "keys {keys:?} produced stems {stems:?} that collide after Win32 normalization"
                );
            }
        }
    }

    #[test]
    fn missing_image_comparisons_have_no_visual_export() {
        let old = movie(vec![lossless2(2, &[[1, 2, 3, 255]], 1, 1)], 24.0);
        let new = movie(
            vec![lossless2(2, &[[1, 2, 3, 255], [4, 5, 6, 255]], 2, 1)],
            24.0,
        );
        let mut report = run(&old, &new);
        let asset = report
            .assets
            .iter_mut()
            .find(|asset| asset.kind == Kind::Images)
            .unwrap();
        let AssetChange::Modified { image, .. } = &mut asset.change else {
            panic!("paired image asset")
        };
        *image = None;
        assert!(render_visual_diffs(&old, &new, &report).is_empty());
    }

    #[test]
    fn visual_diffs_are_valid_pngs() {
        let old = movie(vec![lossless2(2, &[[1, 2, 3, 255]], 1, 1)], 24.0);
        let new = movie(
            vec![lossless2(2, &[[1, 2, 3, 255], [9, 8, 7, 255]], 2, 1)],
            24.0,
        );
        let report = run(&old, &new);
        let visuals = render_visual_diffs(&old, &new, &report);
        assert_eq!(visuals.len(), 1, "{report:#?}");
        assert_eq!(visuals[0].key, "images:2");
        let old_decoded = image::load_from_memory(&visuals[0].old_png).unwrap().to_rgba8();
        let new_decoded = image::load_from_memory(&visuals[0].new_png).unwrap().to_rgba8();
        assert_eq!(old_decoded.dimensions(), (1, 1));
        assert_eq!(old_decoded.get_pixel(0, 0).0, [1, 2, 3, 255]);
        assert_eq!(new_decoded.dimensions(), (2, 1));
        assert_eq!(new_decoded.get_pixel(0, 0).0, [1, 2, 3, 255]);
        assert_eq!(new_decoded.get_pixel(1, 0).0, [9, 8, 7, 255]);

        // Reversing old/new swaps the exported PNG sides faithfully.
        let rev_report = run(&new, &old);
        let rev_visuals = render_visual_diffs(&new, &old, &rev_report);
        assert_eq!(rev_visuals.len(), 1);
        let rev_old = image::load_from_memory(&rev_visuals[0].old_png).unwrap().to_rgba8();
        let rev_new = image::load_from_memory(&rev_visuals[0].new_png).unwrap().to_rgba8();
        assert_eq!(rev_old.dimensions(), (2, 1));
        assert_eq!(rev_old.get_pixel(1, 0).0, [9, 8, 7, 255]);
        assert_eq!(rev_new.dimensions(), (1, 1));
        assert_eq!(rev_new.get_pixel(0, 0).0, [1, 2, 3, 255]);
    }

    #[test]
    fn several_changed_images_encode_in_parallel_and_keep_report_order() {
        // Three distinct changed image IDs: enters the parallel branch (`jobs.len() == 3`) and
        // returns all three PNG pairs in deterministic report order with exact pixel ownership.
        let old = movie(
            vec![
                lossless2(10, &[[10, 0, 0, 255]], 1, 1),
                lossless2(2, &[[0, 20, 0, 255]], 1, 1),
                lossless2(5, &[[0, 0, 30, 255]], 1, 1),
            ],
            24.0,
        );
        let new = movie(
            vec![
                lossless2(10, &[[110, 0, 0, 255]], 1, 1),
                lossless2(2, &[[0, 120, 0, 255]], 1, 1),
                lossless2(5, &[[0, 0, 130, 255]], 1, 1),
            ],
            24.0,
        );
        let report = run(&old, &new);
        assert_eq!(super::DEFAULT_VISUAL_CONCURRENCY, 1);
        let serial = render_visual_diffs(&old, &new, &report);
        let visuals = render_visual_diffs_with_threads(&old, &new, &report, 3).unwrap();
        assert_eq!(serial.len(), visuals.len());
        for (a, b) in serial.iter().zip(&visuals) {
            assert_eq!(a.key, b.key);
            assert_eq!(a.old_png, b.old_png);
            assert_eq!(a.new_png, b.new_png);
        }
        assert_eq!(visuals.len(), 3, "{report:#?}");
        let expected: [(&str, [u8; 4], [u8; 4]); 3] = [
            ("images:10", [10, 0, 0, 255], [110, 0, 0, 255]),
            ("images:2", [0, 20, 0, 255], [0, 120, 0, 255]),
            ("images:5", [0, 0, 30, 255], [0, 0, 130, 255]),
        ];
        for (visual, (key, old_px, new_px)) in visuals.iter().zip(expected) {
            assert_eq!(visual.key, key);
            let old_img = image::load_from_memory(&visual.old_png).unwrap().to_rgba8();
            let new_img = image::load_from_memory(&visual.new_png).unwrap().to_rgba8();
            assert_eq!(old_img.dimensions(), (1, 1));
            assert_eq!(new_img.dimensions(), (1, 1));
            assert_eq!(old_img.get_pixel(0, 0).0, old_px);
            assert_eq!(new_img.get_pixel(0, 0).0, new_px);
        }
    }

    #[test]
    fn streaming_visual_diffs_keep_order_match_vec_and_stop_on_callback_error() {
        let old = movie(
            vec![
                lossless2(10, &[[10, 0, 0, 255]], 1, 1),
                lossless2(2, &[[0, 20, 0, 255]], 1, 1),
                lossless2(5, &[[0, 0, 30, 255]], 1, 1),
            ],
            24.0,
        );
        let new = movie(
            vec![
                lossless2(10, &[[110, 0, 0, 255]], 1, 1),
                lossless2(2, &[[0, 120, 0, 255]], 1, 1),
                lossless2(5, &[[0, 0, 130, 255]], 1, 1),
            ],
            24.0,
        );
        let report = run(&old, &new);
        let expected_keys = ["images:10", "images:2", "images:5"];

        let vec_visuals = render_visual_diffs(&old, &new, &report);
        assert_eq!(
            vec_visuals.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
            expected_keys
        );
        let mut streamed = Vec::new();
        let caller = std::thread::current().id();
        try_for_each_visual_diff(&old, &new, &report, |visual| {
            assert_eq!(std::thread::current().id(), caller);
            streamed.push(visual);
            Ok(())
        })
        .unwrap();
        assert_eq!(streamed.len(), vec_visuals.len());
        for (streamed_visual, vec_visual) in streamed.iter().zip(&vec_visuals) {
            assert_eq!(streamed_visual.key, vec_visual.key);
            assert_eq!(streamed_visual.old_png, vec_visual.old_png);
            assert_eq!(streamed_visual.new_png, vec_visual.new_png);
        }

        // A callback error stops delivery after the failing pair; later pairs are not decoded.
        let mut delivered = Vec::new();
        let error = try_for_each_visual_diff(&old, &new, &report, |visual| {
            delivered.push(visual.key);
            if delivered.len() == 2 {
                return Err(crate::Error::Other("stop after second".into()));
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(delivered, expected_keys[..2]);
        assert!(error.to_string().contains("stop after second"), "{error}");
    }

    #[test]
    fn unicode_case_and_normalization_equivalent_keys_produce_distinct_ascii_stems() {
        let mut used = std::collections::BTreeSet::new();
        let keys = [
            "Ä",          // NFC uppercase
            "ä",          // NFC lowercase
            "A\u{0308}",  // NFD uppercase
            "a\u{0308}",  // NFD lowercase
            "é",          // NFC
            "e\u{0301}",  // NFD
            "_u00c4_",    // literal ASCII colliding with escaped Ä
        ];
        let stems: Vec<String> = keys
            .iter()
            .map(|k| unique_visual_stem(k, &mut used))
            .collect();
        let mut folded = std::collections::BTreeSet::new();
        for stem in &stems {
            assert!(stem.is_ascii(), "stem {stem:?} must be pure ASCII to avoid NFD/NFC/case volume collisions");
            assert!(
                folded.insert(stem.trim_end_matches(['.', ' ']).to_ascii_lowercase()),
                "keys {keys:?} produced colliding stems {stems:?}"
            );
        }
    }

    #[test]
    fn render_visual_diffs_with_threads_respects_sequential_and_bounded_pools() {
        let old = movie(
            vec![
                lossless2(1, &[[1, 0, 0, 255]], 1, 1),
                lossless2(2, &[[2, 0, 0, 255]], 1, 1),
                lossless2(3, &[[3, 0, 0, 255]], 1, 1),
                lossless2(4, &[[4, 0, 0, 255]], 1, 1),
            ],
            24.0,
        );
        let new = movie(
            vec![
                lossless2(1, &[[11, 0, 0, 255]], 1, 1),
                lossless2(2, &[[12, 0, 0, 255]], 1, 1),
                lossless2(3, &[[13, 0, 0, 255]], 1, 1),
                lossless2(4, &[[14, 0, 0, 255]], 1, 1),
            ],
            24.0,
        );
        let report = run(&old, &new);

        // threads <= 1 runs strictly on the caller thread without spawning a Rayon pool.
        let caller = std::thread::current().id();
        let noop = || {};
        for threads in [0, 1] {
            let observed = std::sync::Mutex::new(Vec::new());
            let on_job = || observed.lock().unwrap().push(std::thread::current().id());
            let hooks = VisualJobHooks { on_start: &on_job, on_end: &noop };
            let visuals = render_visual_diffs_with_threads_hooked(
                &old,
                &new,
                &report,
                threads,
                &VisualRenderLimits::default(),
                &hooks,
            )
            .unwrap();
            assert_eq!(visuals.len(), 4);
            let ids = observed.into_inner().unwrap();
            assert_eq!(ids.len(), 4);
            assert!(
                ids.iter().all(|&id| id == caller),
                "threads={threads} must execute strictly on the calling thread"
            );
        }

        // threads = 2 runs inside a dedicated bounded pool (`lumen-visual-*`) of at most 2 threads.
        let observed = std::sync::Mutex::new(Vec::new());
        let on_job = || {
            let current = std::thread::current();
            observed
                .lock()
                .unwrap()
                .push((current.id(), current.name().map(str::to_owned)));
        };
        let hooks = VisualJobHooks { on_start: &on_job, on_end: &noop };
        let visuals = render_visual_diffs_with_threads_hooked(
            &old,
            &new,
            &report,
            2,
            &VisualRenderLimits::default(),
            &hooks,
        )
        .unwrap();
        assert_eq!(visuals.len(), 4);
        assert_eq!(
            visuals.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
            vec!["images:1", "images:2", "images:3", "images:4"]
        );
        let entries = observed.into_inner().unwrap();
        let distinct_threads: std::collections::HashSet<_> =
            entries.iter().map(|(id, _)| *id).collect();
        assert!(distinct_threads.len() <= 2, "pool exceeded thread bound: {distinct_threads:?}");
        assert!(
            entries
                .iter()
                .all(|(_, name)| name.as_deref().is_some_and(|n| n.starts_with("lumen-visual-"))),
            "bounded pool must not spill onto the global Rayon pool: {entries:?}"
        );

        // Public wrapper produces the same ordered output.
        let public = render_visual_diffs_with_threads(&old, &new, &report, 2).unwrap();
        assert_eq!(public.len(), 4);
    }

    #[test]
    fn large_image_batches_cap_concurrency_and_keep_report_order() {
        let dims = [
            (1u16, 64u16, 64u16),
            (2, 64, 64),
            (3, 64, 64),
            (4, 64, 64),
            (5, 64, 64),
            (6, 64, 64),
        ];
        let (old, new, report) = changed_images(&dims);
        let expected_keys = ["images:1", "images:2", "images:3", "images:4", "images:5", "images:6"];
        let caller = std::thread::current().id();
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let seen = Mutex::new(Vec::new());
        let on_start = || {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            let current = std::thread::current();
            seen.lock()
                .unwrap()
                .push((current.id(), current.name().map(str::to_owned)));
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let on_end = || {
            active.fetch_sub(1, Ordering::SeqCst);
        };
        let hooks = VisualJobHooks { on_start: &on_start, on_end: &on_end };
        let visuals = render_visual_diffs_with_threads_hooked(
            &old,
            &new,
            &report,
            2,
            &VisualRenderLimits::default(),
            &hooks,
        )
        .unwrap();
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "two-worker batch must reach the cap but never exceed it"
        );
        assert_eq!(visuals.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(), expected_keys);

        let entries = seen.into_inner().unwrap();
        let distinct: HashSet<_> = entries.iter().map(|(id, _)| *id).collect();
        assert!(distinct.len() <= 2, "concurrency cap exceeded: {distinct:?}");
        assert!(!distinct.contains(&caller));
        assert!(entries
            .iter()
            .all(|(_, name)| name.as_deref().is_some_and(|n| n.starts_with("lumen-visual-"))));

        // Concurrent output matches the sequential call byte-for-byte in report order.
        let sequential = render_visual_diffs_with_limits(
            &old,
            &new,
            &report,
            1,
            &VisualRenderLimits::default(),
        )
        .unwrap();
        assert_eq!(
            sequential.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
            expected_keys
        );
        for (parallel, serial) in visuals.iter().zip(&sequential) {
            assert_eq!(parallel.key, serial.key);
            assert_eq!(parallel.old_png, serial.old_png);
            assert_eq!(parallel.new_png, serial.new_png);
            let old_img = image::load_from_memory(&parallel.old_png).unwrap().to_rgba8();
            let new_img = image::load_from_memory(&parallel.new_png).unwrap().to_rgba8();
            assert_eq!(old_img.dimensions(), (64, 64));
            assert_eq!(new_img.dimensions(), (64, 64));
            assert_eq!(old_img.get_pixel(0, 0).0, [10, 0, 0, 255]);
            assert_eq!(new_img.get_pixel(0, 0).0, [200, 0, 0, 255]);
        }

        // Streaming still delivers the same ordered keys pair-by-pair.
        let mut streamed = Vec::new();
        try_for_each_visual_diff(&old, &new, &report, |visual| {
            streamed.push(visual.key);
            Ok(())
        })
        .unwrap();
        assert_eq!(streamed, expected_keys);
    }

    #[test]
    fn pool_api_reuses_caller_pool_and_honors_explicit_concurrency_cap() {
        let dims = [(1u16, 64u16, 64u16), (2, 64, 64), (3, 64, 64), (4, 64, 64)];
        let (old, new, report) = changed_images(&dims);
        let expected_keys = ["images:1", "images:2", "images:3", "images:4"];
        let caller = std::thread::current().id();

        // A two-worker pool reused across two calls must keep the same worker identities.
        let pool = BigStackPool::new(2, 32 << 20).unwrap();
        let mut seen_ids = Vec::new();
        let mut first_outputs = None;
        for _ in 0..2 {
            let active = AtomicUsize::new(0);
            let peak = AtomicUsize::new(0);
            let seen = Mutex::new(Vec::new());
            let on_start = || {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                let current = std::thread::current();
                seen.lock().unwrap().push(current.id());
                std::thread::sleep(std::time::Duration::from_millis(30));
            };
            let on_end = || {
                active.fetch_sub(1, Ordering::SeqCst);
            };
            let hooks = VisualJobHooks { on_start: &on_start, on_end: &on_end };
            let visuals = render_visual_diffs_with_pool_hooked(
                &pool,
                &old,
                &new,
                &report,
                0,
                &VisualRenderLimits::default(),
                &hooks,
            )
            .unwrap();
            assert_eq!(active.load(Ordering::SeqCst), 0);
            assert!(
                peak.load(Ordering::SeqCst) <= 2,
                "pool width must cap concurrent jobs: {}",
                peak.load(Ordering::SeqCst)
            );
            assert_eq!(
                visuals.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
                expected_keys
            );
            let ids = seen.into_inner().unwrap();
            assert!(ids.iter().all(|&id| id != caller));
            assert!(ids.len() == dims.len());
            seen_ids.extend(ids);
            if let Some(previous) = &first_outputs {
                let previous: &Vec<crate::diff::VisualDiff> = previous;
                for (left, right) in visuals.iter().zip(previous) {
                    assert_eq!(left.key, right.key);
                    assert_eq!(left.old_png, right.old_png);
                    assert_eq!(left.new_png, right.new_png);
                }
            } else {
                first_outputs = Some(visuals);
            }
        }
        let unique: HashSet<_> = seen_ids.into_iter().collect();
        assert!(
            unique.len() <= 2,
            "reused pool spawned new workers instead of reusing its two threads: {unique:?}"
        );

        // A wider pool with explicit concurrency=2 still runs at most two pairs at once.
        let wide_pool = BigStackPool::new(4, 32 << 20).unwrap();
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let on_start = || {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(30));
        };
        let on_end = || {
            active.fetch_sub(1, Ordering::SeqCst);
        };
        let hooks = VisualJobHooks { on_start: &on_start, on_end: &on_end };
        let visuals = render_visual_diffs_with_pool_hooked(
            &wide_pool,
            &old,
            &new,
            &report,
            2,
            &VisualRenderLimits::default(),
            &hooks,
        )
        .unwrap();
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert!(
            peak.load(Ordering::SeqCst) <= 2,
            "explicit concurrency cap ignored by caller pool: {}",
            peak.load(Ordering::SeqCst)
        );
        assert_eq!(
            visuals.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
            expected_keys
        );

        let public = render_visual_diffs_with_pool(
            &wide_pool,
            &old,
            &new,
            &report,
            2,
            &VisualRenderLimits::default(),
        )
        .unwrap();
        assert_eq!(
            public.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
            expected_keys
        );
    }

    #[test]
    fn default_visual_rendering_keeps_every_pair_between_budget_and_unlimited() {
        // 33 pairs of 1920x1080 exceed DEFAULT_VISUAL_PIXEL_BUDGET if both sides are counted;
        // the default API promises the full batch, while same limits with Skip truncate it.
        let dims: Vec<(u16, u16, u16)> = (0..33).map(|i| (i as u16 + 1, 1920, 1080)).collect();
        let (old, new, report) = changed_images(&dims);
        let all = render_visual_diffs(&old, &new, &report);
        assert_eq!(all.len(), dims.len(), "default must not silently omit pairs");
        let truncated = render_visual_diffs_with_limits(
            &old,
            &new,
            &report,
            1,
            &VisualRenderLimits::skip_default(),
        )
        .unwrap();
        assert!(
            truncated.len() < dims.len(),
            "fixture must exceed the default pixel budget; got {}",
            truncated.len()
        );
    }

    #[test]
    fn batch_budgets_error_or_skip_while_preserving_order() {
        // Pair pixel costs: id 1 = 2048, id 2 = 512, id 3 = 2048.
        let dims = [(1u16, 32u16, 32u16), (2, 16, 16), (3, 32, 32)];
        let (old, new, report) = changed_images(&dims);
        let pixel_error = VisualRenderLimits {
            max_total_pixels: 3000,
            max_total_output_bytes: usize::MAX,
            budget_policy: VisualBudgetPolicy::Error,
        };
        let started = AtomicUsize::new(0);
        let on_start = || {
            started.fetch_add(1, Ordering::SeqCst);
        };
        let noop = || {};
        let hooks = VisualJobHooks { on_start: &on_start, on_end: &noop };
        let err = render_visual_diffs_with_threads_hooked(
            &old,
            &new,
            &report,
            2,
            &pixel_error,
            &hooks,
        )
        .unwrap_err();
        assert!(err.to_string().contains("pixel budget"), "{err}");
        assert_eq!(
            started.load(Ordering::SeqCst),
            0,
            "pixel budget check must reject the batch before decoding"
        );

        let all = render_visual_diffs_with_limits(
            &old,
            &new,
            &report,
            2,
            &VisualRenderLimits::unlimited(),
        )
        .unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(
            all.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
            ["images:1", "images:2", "images:3"]
        );

        let pixel_skip = pixel_error.with_budget_policy(VisualBudgetPolicy::Skip);
        let skipped = render_visual_diffs_with_limits(&old, &new, &report, 2, &pixel_skip).unwrap();
        assert_eq!(
            skipped.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
            ["images:1", "images:2"]
        );
        assert_eq!(skipped[0].old_png, all[0].old_png);
        assert_eq!(skipped[1].new_png, all[1].new_png);

        // Output budget: two small images whose combined PNG bytes exceed the budget.
        let (old, new, report) = changed_images(&[(1u16, 8u16, 8u16), (2, 8, 8)]);
        let all = render_visual_diffs_with_threads_and_limits(
            &old,
            &new,
            &report,
            1,
            &VisualRenderLimits::unlimited(),
        )
        .unwrap();
        assert_eq!(all.len(), 2);
        let total_output: usize = all
            .iter()
            .map(|visual| visual.old_png.len() + visual.new_png.len())
            .sum();
        assert!(total_output > 1);
        let output_error = VisualRenderLimits {
            max_total_pixels: u64::MAX,
            max_total_output_bytes: total_output - 1,
            budget_policy: VisualBudgetPolicy::Error,
        };
        let err = render_visual_diffs_with_threads_and_limits(
            &old,
            &new,
            &report,
            2,
            &output_error,
        )
        .unwrap_err();
        assert!(err.to_string().contains("output budget"), "{err}");
        assert!(err.to_string().contains("images:2"), "{err}");

        let output_skip = output_error.with_budget_policy(VisualBudgetPolicy::Skip);
        let kept = render_visual_diffs_with_threads_and_limits(
            &old,
            &new,
            &report,
            2,
            &output_skip,
        )
        .unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].key, "images:1");
        assert_eq!(kept[0].old_png, all[0].old_png);
        assert_eq!(kept[0].new_png, all[0].new_png);
    }
}
