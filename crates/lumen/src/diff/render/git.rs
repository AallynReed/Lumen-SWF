//! The `--format git` renderer: a virtual-file projection of a [`DiffReport`] that reads like
//! a `git diff` over an imaginary tree of `.diff` files — one per SWF header field group,
//! binding set, ABC location, asset, script structure, and script unit view. The projection is
//! human/viewer-readable by design and is NOT `git apply`-compatible: the paths, index digests,
//! and hunk titles describe report entries, never a real checkout. Like the other renderers the
//! output is plain text with no ANSI escapes, and the report is only ever read.

use std::collections::BTreeSet;
use std::io::{self, Write};

use super::super::line_diff::diff_lines;
use super::super::{
    AbcMetaChange, AssetChange, BindingChange, CodeViewKind, DiffReport, FrameEventShift,
    RenderOptions, ScriptChange, ScriptDiff, ScriptLanguage, SemanticVerdict, UnitDiff,
};
use super::common::{
    field_lines, footer_tip, frame_shift_line, line_counts, parse_unit_note, split_line,
    view_lines_with, view_title, whole_script_cleanups, whole_script_hunk_lines_prepared,
    write_summary, ViewCleanup,
};
use super::style::{id, percent, plain, short_hash, DigestStyle};
use super::text::TextMode;
use crate::diff::{is_reserved_windows_name, visual_stem};
use crate::export::Kind;

/// The digest side length of an `index` line: twelve hex digits, matching `short_hash`.
const INDEX_ZEROS: &str = "000000000000";

struct Hunk {
    old_start: usize,
    old_lines: usize,
    new_start: usize,
    new_lines: usize,
    note: Option<String>,
    lines: Vec<(char, String)>,
}

struct Block {
    old_path: String,
    new_path: String,
    similarity: Option<String>,
    index: Option<(String, String)>,
    dev_null_old: bool,
    dev_null_new: bool,
    hunks: Vec<Hunk>,
}

/// Reserve `path` in the projection, falling back to `_2`, `_3`, … suffixes when sanitization
/// already mapped another entry to the same virtual file.
fn allocate_unique_path(path: &str, paths: &mut BTreeSet<String>) -> String {
    if paths.insert(path.to_owned()) {
        return path.to_owned();
    }
    let (stem, suffix) = [".as.diff", ".pcode.diff", ".text.diff", ".diff"]
        .into_iter()
        .find_map(|suffix| path.strip_suffix(suffix).map(|stem| (stem, suffix)))
        .unwrap_or((path, ""));
    for ordinal in 2.. {
        let candidate = format!("{stem}_{ordinal}{suffix}");
        if paths.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("the ordinal sequence always finds a free path")
}

impl Block {
    /// A two-sided virtual file at one path.
    fn file(path: &str) -> Self {
        Self {
            old_path: path.to_owned(),
            new_path: path.to_owned(),
            similarity: None,
            index: None,
            dev_null_old: false,
            dev_null_new: false,
            hunks: Vec::new(),
        }
    }

    /// A one-sided file: the missing side reads `/dev/null`, and `hash12` — when the caller
    /// has a content digest — fills the other side's `index` while the null side keeps twelve
    /// zeros, exactly as git spells a created or deleted file.
    fn one_sided(path: &str, added: bool, hash12: Option<&str>) -> Self {
        let index = hash12.map(|hash| {
            if added {
                (INDEX_ZEROS.to_owned(), hash.to_owned())
            } else {
                (hash.to_owned(), INDEX_ZEROS.to_owned())
            }
        });
        Self {
            dev_null_old: added,
            dev_null_new: !added,
            index,
            ..Self::file(path)
        }
    }

    /// A rename: the old path on the left, the new path on the right, and no body unless the
    /// caller attaches one.
    fn renamed(old_path: &str, new_path: &str, similarity: String) -> Self {
        Self {
            old_path: old_path.to_owned(),
            new_path: new_path.to_owned(),
            similarity: Some(similarity),
            ..Self::file("")
        }
    }

    fn write(mut self, out: &mut dyn Write, paths: &mut BTreeSet<String>) -> io::Result<()> {
        // Sanitization can map distinct unit names or asset keys to the same file.
        if self.similarity.is_some() {
            // Both ends of a rename are files of their own: allocating them separately keeps a
            // rename whose keys sanitize alike (`x.diff` -> `x_2.diff`) instead of collapsing
            // onto itself, and keeps two renames from sharing one `from` path. The old side
            // goes first so it owns the unsuffixed name.
            self.old_path = allocate_unique_path(&self.old_path, paths);
            self.new_path = allocate_unique_path(&self.new_path, paths);
        } else {
            let unique = allocate_unique_path(&self.new_path, paths);
            self.old_path.clone_from(&unique);
            self.new_path = unique;
        }
        // The `a/` and `b/` prefixes are part of the path git quotes, so a name that needs
        // C-style quoting is quoted together with its prefix.
        let a = git_path(&format!("a/{}", self.old_path));
        let b = git_path(&format!("b/{}", self.new_path));
        writeln!(out, "diff --git {a} {b}")?;
        if let Some(similarity) = &self.similarity {
            writeln!(out, "similarity index {similarity}")?;

            writeln!(out, "rename from {}", git_path(&self.old_path))?;
            writeln!(out, "rename to {}", git_path(&self.new_path))?;
        }
        if let Some((old, new)) = &self.index {
            writeln!(out, "index {}..{}", plain(old), plain(new))?;
        }
        if self.hunks.is_empty() {
            return Ok(());
        }
        writeln!(
            out,
            "--- {}",
            if self.dev_null_old { "/dev/null" } else { &a }
        )?;
        writeln!(
            out,
            "+++ {}",
            if self.dev_null_new { "/dev/null" } else { &b }
        )?;
        for hunk in &self.hunks {
            write!(
                out,
                "@@ -{},{} +{},{} @@",
                hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
            )?;
            if let Some(note) = &hunk.note {
                write!(out, " {}", plain(note))?;
            }
            writeln!(out)?;
            for (prefix, text) in &hunk.lines {
                writeln!(out, "{prefix}{}", plain(text))?;
            }
        }
        Ok(())
    }
}

/// Counts both sides' lines for the lines that are actually printed — a context line counts
/// on both sides, exactly as the unified format defines it. Starts stay as the report set
/// them: a side whose lines were all filtered keeps the position of the preceding line (git's
/// `-start,0` form), not `0`.
fn finalize_hunk(
    old_start: usize,
    new_start: usize,
    lines: Vec<(char, String)>,
    note: Option<String>,
) -> Hunk {
    let mut old_lines = 0usize;
    let mut new_lines = 0usize;
    for (prefix, _) in &lines {
        match prefix {
            '-' => old_lines += 1,
            '+' => new_lines += 1,
            _ => {
                old_lines += 1;
                new_lines += 1;
            }
        }
    }
    Hunk {
        old_start,
        new_start,
        old_lines,
        new_lines,
        note,
        lines,
    }
}

/// One whole-script hunk after semantic cleanup, before its printed line counts and (when
/// filtering happened) recomputed virtual starts are finalized.
struct PreparedHunk {
    lines: Option<Vec<(char, String)>>,
    filtered: bool,
    old_start: usize,
    new_start: usize,
    note: Option<String>,
}

/// Finalize a virtual file's whole-script hunks. When semantic filtering removed lines from
/// any hunk of the file, recompute the subsequent hunk starts from printed counts so the
/// virtual line ranges stay contiguous instead of overlapping stale report coordinates; a file
/// with no filtered lines keeps the report starts unchanged.
fn finalize_prepared_hunks(prepared: Vec<PreparedHunk>) -> Vec<Hunk> {
    let filtered = prepared.iter().any(|hunk| hunk.filtered);
    let (mut old_next, mut new_next) = (1usize, 1usize);
    let mut out = Vec::new();
    for prepared in prepared {
        let Some(lines) = prepared.lines else {
            continue;
        };
        let (old_lines, new_lines) = line_counts(&lines);
        let (old_start, new_start) = if filtered {
            let old_start = if old_lines > 0 {
                let start = old_next;
                old_next += old_lines;
                start
            } else {
                0
            };
            let new_start = if new_lines > 0 {
                let start = new_next;
                new_next += new_lines;
                start
            } else {
                0
            };
            (old_start, new_start)
        } else {
            (prepared.old_start, prepared.new_start)
        };
        out.push(Hunk {
            old_start,
            old_lines,
            new_start,
            new_lines,
            note: prepared.note,
            lines,
        });
    }
    out
}

/// A hunk assembled from scratch (swf fields, bindings, abc details, asset facts, structure
/// fields): one hunk starting at line 1 on whichever side has lines.
fn whole_block_hunk(lines: Vec<(char, String)>, note: Option<String>) -> Hunk {
    let start = |count: usize| if count > 0 { 1 } else { 0 };
    let probe = finalize_hunk(0, 0, lines, note);
    Hunk {
        old_start: start(probe.old_lines),
        new_start: start(probe.new_lines),
        ..probe
    }
}

/// One-sided field lines for an added or removed ABC container: only the existing side's
/// value is printed.
fn one_sided_field_lines(
    fields: &[super::super::FieldChange],
    mode: TextMode,
    added: bool,
) -> Vec<(char, String)> {
    let prefix = if added { '+' } else { '-' };
    fields
        .iter()
        .map(|field| {
            let value = if added { &field.new } else { &field.old };
            (
                prefix,
                format!(
                    "{}: {}",
                    mode.field_name(&field.field),
                    mode.field(&field.field, value, DigestStyle::Full)
                ),
            )
        })
        .collect()
}

/// The `--format git` entry point: the fixed two-line banner, one block per virtual file,
/// then the `# Summary` / `# Tip` footer.
pub(in crate::diff) fn format_git(
    report: &DiffReport,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> io::Result<()> {
    writeln!(
        out,
        "# Virtual SWF diff generated by lumen-swf-cli --format git"
    )?;
    writeln!(
        out,
        "# Note: This is a human/viewer-readable projection, NOT a standard `git apply`-compatible git diff."
    )?;
    let mode = TextMode::for_report(report);
    let mut paths = BTreeSet::new();
    if !report.header.is_empty() {
        let mut block = Block::file("swf/header.diff");
        block.hunks = vec![whole_block_hunk(
            field_lines(&report.header, TextMode::Raw, DigestStyle::Full),
            None,
        )];
        block.write(out, &mut paths)?;
    }
    if !report.swf.is_empty() {
        let mut block = Block::file("swf/metadata.diff");
        block.hunks = vec![whole_block_hunk(
            field_lines(&report.swf, TextMode::Raw, DigestStyle::Full),
            None,
        )];
        block.write(out, &mut paths)?;
    }
    if !report.bindings.is_empty() {
        let mut lines = Vec::new();
        for binding in &report.bindings {
            let kind = binding.kind.short_name();
            let name = plain(&binding.name);
            match &binding.change {
                BindingChange::Added { target } => {
                    lines.push(('+', format!("{kind} {name} -> {}", plain(target))));
                }
                BindingChange::Removed { target } => {
                    lines.push(('-', format!("{kind} {name} -> {}", plain(target))));
                }
                BindingChange::Modified {
                    old_target,
                    new_target,
                } => {
                    lines.push(('-', format!("{kind} {name} -> {}", plain(old_target))));
                    lines.push(('+', format!("{kind} {name} -> {}", plain(new_target))));
                }
            }
        }
        let mut block = Block::file("swf/bindings.diff");
        block.hunks = vec![whole_block_hunk(lines, None)];
        block.write(out, &mut paths)?;
    }
    for abc in &report.abc {
        let path = format!("abc/{}.diff", path_slug(&abc.location));
        let (added, lines) = match &abc.change {
            AbcMetaChange::Added { details } => {
                (Some(true), one_sided_field_lines(details, TextMode::Raw, true))
            }
            AbcMetaChange::Removed { details } => {
                (Some(false), one_sided_field_lines(details, TextMode::Raw, false))
            }
            AbcMetaChange::Modified { details } => {
                (None, field_lines(details, TextMode::Raw, DigestStyle::Full))
            }
        };
        if lines.is_empty() {
            continue;
        }
        let mut block = match added {
            Some(added) => Block::one_sided(&path, added, None),
            None => Block::file(&path),
        };
        block.hunks = vec![whole_block_hunk(lines, None)];
        block.write(out, &mut paths)?;
    }
    for asset in &report.assets {
        let stem = (opts.visuals_dir.is_some() && asset.kind == Kind::Images)
            .then(|| opts.visual_stems.get(&asset.key))
            .flatten()
            .map(String::as_str);
        for block in asset_blocks(asset, opts, stem) {
            block.write(out, &mut paths)?;
        }
    }
    for script in &report.scripts {
        for block in script_blocks(script, mode) {
            block.write(out, &mut paths)?;
        }
    }
    if !report.incomplete.is_empty() {
        let lines = report
            .incomplete
            .iter()
            .map(|entry| {
                let bytes = match entry.raw_bytes_differ {
                    Some(true) => "raw bytes differ",
                    Some(false) => "raw bytes identical",
                    None => "raw bytes unavailable on one side",
                };
                (
                    '+',
                    format!(
                        "! {} {}: {} ({})",
                        plain(&entry.side),
                        plain(&entry.location),
                        plain(&entry.reason),
                        bytes
                    ),
                )
            })
            .collect();
        let mut block = Block::one_sided("diagnostics/incomplete.diff", true, None);
        block.hunks = vec![whole_block_hunk(
            lines,
            Some(String::from("virtual projection")),
        )];
        block.write(out, &mut paths)?;
    }
    if !report.warnings.is_empty() {
        let lines = report
            .warnings
            .iter()
            .map(|warning| ('+', plain(warning).into_owned()))
            .collect();
        let mut block = Block::one_sided("diagnostics/warnings.diff", true, None);
        block.hunks = vec![whole_block_hunk(
            lines,
            Some(String::from("virtual projection")),
        )];
        block.write(out, &mut paths)?;
    }
    write_summary(report, out)?;
    match footer_tip(report, opts) {
        Some(tip) => writeln!(out, "{}", plain(&tip))?,
        None => writeln!(
            out,
            "# Tip: use --format unified for the full line-by-line report."
        )?,
    }
    Ok(())
}

/// The virtual path of one asset: `assets/<kind dir>/<sanitized key>.diff`. The key uses the
/// same mapping `--export-visuals` applies to its PNG stems, with dots folded so `.diff`
/// stays the only suffix on the virtual file.
fn asset_path(kind: Kind, key: &str) -> String {
    format!("assets/{}/{}.diff", kind.dir(), asset_slug(key))
}

fn asset_slug(key: &str) -> String {
    visual_stem(key).replace('.', "_")
}

/// The three identity lines of an asset at one state, all prefixed with `prefix`.
fn identity_lines(
    prefix: char,
    character_id: Option<u16>,
    bytes: usize,
    hash: &str,
) -> Vec<(char, String)> {
    identity_strings(character_id, bytes, hash)
        .into_iter()
        .map(|line| (prefix, line))
        .collect()
}

/// `id: 80`, `bytes: 12450`, `blake3: <12 hex>` — the fixed field order every asset state
/// uses, so a changed field lines up as context against the other state.
fn identity_strings(character_id: Option<u16>, bytes: usize, hash: &str) -> Vec<String> {
    vec![
        format!("id: {}", id(character_id)),
        format!("bytes: {bytes}"),
        format!("blake3: {}", short_hash(hash)),
    ]
}

/// The main block of one asset: identity lines (`id`, bytes, blake3) for every state, plus
/// decoded details, image lines, and the visual pair reference for modified bitmaps.
fn asset_blocks(
    asset: &super::super::AssetDiff,
    opts: &RenderOptions,
    png_stem: Option<&str>,
) -> Vec<Block> {
    let path = asset_path(asset.kind, &asset.key);
    let mut blocks = Vec::new();
    match &asset.change {
        AssetChange::Added {
            new_id,
            new_hash,
            new_bytes,
        } => {
            let mut block = Block::one_sided(&path, true, Some(&short_hash(new_hash)));
            block.hunks = vec![whole_block_hunk(
                identity_lines('+', *new_id, *new_bytes, new_hash),
                None,
            )];
            blocks.push(block);
        }
        AssetChange::Removed {
            old_id,
            old_hash,
            old_bytes,
        } => {
            let mut block = Block::one_sided(&path, false, Some(&short_hash(old_hash)));
            block.hunks = vec![whole_block_hunk(
                identity_lines('-', *old_id, *old_bytes, old_hash),
                None,
            )];
            blocks.push(block);
        }
        AssetChange::Modified {
            old_id,
            new_id,
            old_hash,
            new_hash,
            old_bytes,
            new_bytes,
            details,
            text_hunks,
            image,
        } => {
            let old_identity = identity_strings(*old_id, *old_bytes, old_hash);
            let new_identity = identity_strings(*new_id, *new_bytes, new_hash);
            let mut lines = Vec::new();
            // The three identity fields are the first lines of the virtual file; an unchanged
            // field (typically the character id) stays a context line.
            for hunk in diff_lines(&old_identity, &new_identity, 3, None) {
                for line in hunk.lines {
                    let (prefix, text) = split_line(&line);
                    lines.push((prefix, text.to_owned()));
                }
            }
            if lines.is_empty() {
                lines.extend(old_identity.iter().map(|line| (' ', line.clone())));
            }
            lines.extend(field_lines(details, TextMode::Raw, DigestStyle::Short));
            lines.extend(image_lines(image.as_ref(), opts, png_stem));
            let mut block = Block::file(&path);
            block.index = Some((
                short_hash(old_hash).to_owned(),
                short_hash(new_hash).to_owned(),
            ));
            block.hunks = vec![finalize_hunk(1, 1, lines, None)];
            blocks.push(block);
            if !text_hunks.is_empty() {
                let mut text = Block::file(&format!(
                    "assets/{}/{}.text.diff",
                    asset.kind.dir(),
                    asset_slug(&asset.key)
                ));
                text.hunks = text_hunks
                    .iter()
                    .map(|hunk| {
                        finalize_hunk(
                            hunk.old_start,
                            hunk.new_start,
                            hunk.lines
                                .iter()
                                .map(|line| {
                                    let (prefix, text) = split_line(line);
                                    (prefix, plain(text).into_owned())
                                })
                                .collect(),
                            hunk.header_note.clone(),
                        )
                    })
                    .collect();
                blocks.push(text);
            }
        }
        AssetChange::IdShifted {
            old_id,
            new_id,
            hash,
        } => {
            // Byte-identical payload under a moved character id: the index digests agree, the
            // blake3 line is context, and the id is the only thing the hunk changes.
            let hash12 = short_hash(hash).to_owned();
            let mut block = Block::file(&path);
            block.index = Some((hash12.clone(), hash12.clone()));
            block.hunks = vec![whole_block_hunk(
                vec![
                    (' ', format!("blake3: {hash12}")),
                    ('-', format!("id: {old_id}")),
                    ('+', format!("id: {new_id}")),
                ],
                None,
            )];
            blocks.push(block);
        }
        AssetChange::Renamed {
            old_key,
            new_key,
            old_id,
            new_id,
            hash,
            ..
        } => {
            let old_path = asset_path(asset.kind, old_key);
            let new_path = asset_path(asset.kind, new_key);
            let mut block = Block::renamed(&old_path, &new_path, String::from("100%"));
            let mut lines = Vec::new();
            if old_path == new_path && old_key != new_key {
                // Two keys that sanitize to one file would otherwise read as a rename of
                // nothing: the key lines make the move visible in the body.
                lines.push(('-', format!("key: {}", plain(old_key))));
                lines.push(('+', format!("key: {}", plain(new_key))));
            }
            if old_id != new_id {
                // The payload is identical but the character id a consumer addresses it by
                // moved: attach the id hunk to the rename block, as git attaches content
                // hunks to a rename with edits.
                lines.push(('-', format!("id: {}", id(*old_id))));
                lines.push(('+', format!("id: {}", id(*new_id))));
            }
            if !lines.is_empty() {
                let hash12 = short_hash(hash).to_owned();
                block.index = Some((hash12.clone(), hash12.clone()));
                block.hunks = vec![whole_block_hunk(lines, None)];
            }
            blocks.push(block);
        }
    }
    blocks
}

/// The decoded image comparison lines of one changed bitmap: the dimensions on both sides
/// when the size changed, `pixels: identical` for a pure re-encode, the changed-pixel ratio
/// otherwise, and — when the caller exports visuals — the PNG pair the CLI writes.
fn image_lines(
    image: Option<&super::super::ImageDiff>,
    opts: &RenderOptions,
    png_stem: Option<&str>,
) -> Vec<(char, String)> {
    let Some(image) = image else {
        return Vec::new();
    };
    let (old_width, old_height) = image.old_dimensions;
    let (new_width, new_height) = image.new_dimensions;
    let mut lines = Vec::new();
    if (old_width, old_height) != (new_width, new_height) {
        lines.push(('-', format!("dimensions: {old_width}x{old_height}")));
        lines.push(('+', format!("dimensions: {new_width}x{new_height}")));
    } else {
        lines.push((' ', format!("dimensions: {old_width}x{old_height}")));
        if image.pixel_equal {
            lines.push(('+', String::from("pixels: identical")));
        } else if let (Some(changed), Some(total), Some(ratio_bps)) = (
            image.changed_pixels,
            image.total_pixels,
            image.changed_ratio_bps,
        ) {
            lines.push((
                '+',
                format!("pixels_changed: {changed}/{total} ({})", percent(ratio_bps)),
            ));
        }
    }
    if let (Some(dir), Some(stem)) = (opts.visuals_dir.as_deref(), png_stem.filter(|_| !image.pixel_equal)) {
        // The pair the CLI actually writes, named by the same stem rules: a reader can open
        // both PNGs without recomputing anything. Quote paths that contain the ` -> `
        // separator, quotes, control characters, or leading/trailing whitespace so the pair
        // stays single-line and losslessly reversible.
        let dir = format_visual_dir(dir, cfg!(windows));
        let sep = if dir.is_empty() || dir.ends_with('/') {
            ""
        } else {
            "/"
        };
        let pair = |side: &str| format_visual_path(&format!("{dir}{sep}{stem}.{side}.png"));
        lines.push((
            '+',
            format!("visual_diff: {} -> {}", pair("old"), pair("new")),
        ));
    }
    lines
}

fn format_visual_path(path: &str) -> String {
    let needs_quote = path.is_empty()
        || path.contains(" -> ")
        || path.contains('"')
        || path.chars().any(char::is_control)
        || path.starts_with(char::is_whitespace)
        || path.ends_with(char::is_whitespace);
    if !needs_quote {
        return path.to_owned();
    }
    let mut out = String::with_capacity(path.len() + 2);
    out.push('"');
    for c in path.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{b}' => out.push_str("\\v"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                for byte in c.to_string().as_bytes() {
                    out.push_str(&format!("\\{byte:03o}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The export directory as the CLI spells it on this platform. Windows accepts `\` in a path
/// and the projected pair normalizes it to `/`; on every other platform a backslash is an
/// ordinary file-name character, so rewriting it would name a file the CLI never wrote.
fn format_visual_dir(dir: &str, windows_separators: bool) -> std::borrow::Cow<'_, str> {
    if windows_separators {
        std::borrow::Cow::Owned(dir.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(dir)
    }
}

/// The blocks of one script: a rename block for a renamed script, then its structure file,
/// then one file per unit view. AS2 scripts are verbatim source, so they always render in raw
/// mode; AS3 scripts follow the report's mode.
fn script_blocks(script: &ScriptDiff, report_mode: TextMode) -> Vec<Block> {
    let mode = match script.language {
        ScriptLanguage::As2 => TextMode::Raw,
        ScriptLanguage::As3 => report_mode,
    };
    let mut blocks = Vec::new();
    match &script.change {
        ScriptChange::Added { hunks } | ScriptChange::Removed { hunks } => {
            let added = matches!(script.change, ScriptChange::Added { .. });
            let base = key_base(script.language, &script.key);
            let cleanups = whole_script_cleanups(hunks, mode);
            let mut structure: Vec<PreparedHunk> = Vec::new();
            let mut unit_order = Vec::new();
            let mut units: std::collections::BTreeMap<_, Vec<PreparedHunk>> = Default::default();
            for (hunk, cleanup) in hunks.iter().zip(&cleanups) {
                let (lines, filtered) = whole_script_hunk_lines_prepared(hunk, mode, cleanup);
                let note = hunk.header_note.as_deref().unwrap_or_default();
                let prepared = PreparedHunk {
                    lines,
                    filtered,
                    old_start: hunk.old_start,
                    new_start: hunk.new_start,
                    note: hunk.header_note.clone(),
                };
                if let Some(unit) = parse_unit_note(note) {
                    let prepared = PreparedHunk {
                        note: Some(mode.field_name(&unit.title)),
                        ..prepared
                    };
                    let key = (unit.name, unit.extension);
                    let entry = units.entry(key.clone()).or_insert_with(|| {
                        unit_order.push(key);
                        Vec::new()
                    });
                    entry.push(prepared);
                } else {
                    // Structure and unrecognised notes stay in source order in their own file.
                    structure.push(prepared);
                }
            }
            if !structure.is_empty() {
                let hunks = finalize_prepared_hunks(structure);
                if !hunks.is_empty() {
                    let mut block =
                        Block::one_sided(&format!("{base}/structure.diff"), added, None);
                    block.hunks = hunks;
                    blocks.push(block);
                }
            }
            for key in unit_order {
                let prepared = units.remove(&key).unwrap_or_default();
                let hunks = finalize_prepared_hunks(prepared);
                if hunks.is_empty() {
                    continue;
                }
                let mut block = Block::one_sided(
                    &format!(
                        "{base}/{}.{}.diff",
                        slug_component(&mode.field_name(&key.0)),
                        key.1
                    ),
                    added,
                    None,
                );
                block.hunks = hunks;
                blocks.push(block);
            }
        }
        ScriptChange::Modified { structure, units }
        | ScriptChange::Renamed {
            structure, units, ..
        } => {
            let new_base = if let ScriptChange::Renamed {
                old_key,
                new_key,
                similarity_bps,
                ..
            } = &script.change
            {
                let old_base = key_base(script.language, old_key);
                let base = key_base(script.language, new_key);
                let mut block = Block::renamed(
                    &format!("{old_base}.diff"),
                    &format!("{base}.diff"),
                    percent(*similarity_bps),
                );
                if old_base == base && old_key != new_key {
                    // Distinct keys that slug to one path: the key lines make the rename
                    // visible, as they do for a colliding asset rename.
                    block.hunks = vec![whole_block_hunk(
                        vec![
                            ('-', format!("key: {}", plain(old_key))),
                            ('+', format!("key: {}", plain(new_key))),
                        ],
                        None,
                    )];
                }
                blocks.push(block);
                base
            } else {
                key_base(script.language, &script.key)
            };
            blocks.extend(structure_block(
                &new_base,
                structure,
                &script.frame_event_shifts,
                mode,
            ));
            let mut viewless: Vec<&UnitDiff> = Vec::new();
            for unit in units {
                if unit.views.is_empty() {
                    viewless.push(unit);
                    continue;
                }
                for view in &unit.views {
                    blocks.push(view_block(&new_base, &unit.name, unit.verdict, view, mode));
                }
            }
            // A unit with no views has no file of its own, so it vanishes as soon as a sibling
            // block (a rename, a structure entry) is already visible. The per-unit fallback
            // applies only in that case: a script whose *only* content is a viewless unit still
            // collapses to the single `structure.diff` state block that names the unit and its
            // verdict (`a_unit_without_views_emits_a_state_file`).
            if !blocks.is_empty() {
                for unit in viewless {
                    blocks.push(empty_unit_block(&new_base, unit, mode));
                }
            }
        }
    }
    if blocks.is_empty() {
        blocks.push(state_block(script, mode));
    }
    blocks
}

/// The one-word label a unit verdict prints after its name.
fn verdict_label(verdict: SemanticVerdict) -> &'static str {
    match verdict {
        SemanticVerdict::Added => "added",
        SemanticVerdict::Removed => "removed",
        SemanticVerdict::NonSemantic => "non-semantic",
        SemanticVerdict::Changed { .. } => "changed",
    }
}

/// Even filtered/empty changes must have a visible virtual file in the summary's projection.
fn state_block(script: &ScriptDiff, mode: TextMode) -> Block {
    let base = if let ScriptChange::Renamed { new_key, .. } = &script.change {
        key_base(script.language, new_key)
    } else {
        key_base(script.language, &script.key)
    };
    let (added, status) = match &script.change {
        ScriptChange::Added { .. } => (Some(true), "added"),
        ScriptChange::Removed { .. } => (Some(false), "removed"),
        ScriptChange::Modified { .. } => (None, "changed"),
        ScriptChange::Renamed { .. } => (None, "renamed"),
    };
    let mut lines = vec![(
        if added == Some(false) { '-' } else { '+' },
        format!("status: {status} (source hunks unavailable or filtered)"),
    )];
    if let Some(units) = match &script.change {
        ScriptChange::Modified { units, .. } | ScriptChange::Renamed { units, .. } => Some(units),
        _ => None,
    } {
        for unit in units {
            let verdict = verdict_label(unit.verdict);
            lines.push((
                '+',
                format!("unit: {} ({verdict})", mode.field_name(&unit.name)),
            ));
        }
    }
    let mut block = match added {
        Some(added) => Block::one_sided(&format!("{base}/structure.diff"), added, None),
        None => Block::file(&format!("{base}/structure.diff")),
    };
    block.hunks = vec![whole_block_hunk(lines, Some(String::from("structure")))];
    block
}

/// The `structure.diff` file of one script: class-level field changes followed by the
/// frame-event shift lines as context. Skipped entirely when neither has anything to say.
fn structure_block(
    base: &str,
    structure: &[super::super::FieldChange],
    shifts: &[FrameEventShift],
    mode: TextMode,
) -> Vec<Block> {
    if structure.is_empty() && shifts.is_empty() {
        return Vec::new();
    }
    let mut lines = field_lines(structure, mode, DigestStyle::Full);
    for shift in shifts {
        lines.push((' ', frame_shift_line(shift)));
    }
    if lines.is_empty() {
        return Vec::new();
    }
    let mut block = Block::file(&format!("{base}/structure.diff"));
    block.hunks = vec![whole_block_hunk(lines, Some(String::from("structure")))];
    vec![block]
}

/// One unit view as its own file: `scripts/<base>/<unit slug>.<as|pcode>.diff`, each hunk
/// titled `@@ ... @@ <unit name> [<view label>]` (plus the fallback and p-code similarity
/// notes when the view carries them). Empty views retain a status line.
fn view_block(
    base: &str,
    unit_name: &str,
    verdict: SemanticVerdict,
    view: &super::super::CodeViewDiff,
    mode: TextMode,
) -> Block {
    let (_, extension) = super::common::view_label(view.kind);
    let title = view_title(unit_name, verdict, view, mode);
    let verbatim_body = matches!(view.kind, CodeViewKind::As | CodeViewKind::RawPcode);
    let cleanup = ViewCleanup::for_view_hunks(&view.hunks, verbatim_body, mode);
    let hunks: Vec<Hunk> = view
        .hunks
        .iter()
        .map(|hunk| {
            let lines = view_lines_with(hunk, verbatim_body, mode, &cleanup);
            // Keep the view's own hunk note (e.g. "ActionScript unavailable" or "bytecode
            // changed; ActionScript identical") by appending it to the view title instead of
            // replacing it with the synthesized title.
            let note = match hunk
                .header_note
                .as_deref()
                .map(str::trim)
                .filter(|extra| !extra.is_empty())
            {
                Some(extra) => format!("{title} ({extra})"),
                None => title.clone(),
            };
            finalize_hunk(hunk.old_start, hunk.new_start, lines, Some(note))
        })
        .collect();
    let hunks = if hunks.is_empty() {
        vec![whole_block_hunk(
            vec![(
                if matches!(verdict, SemanticVerdict::Removed) {
                    '-'
                } else {
                    '+'
                },
                String::from("view unavailable (source hunks empty or filtered)"),
            )],
            Some(title),
        )]
    } else {
        hunks
    };
    let path = format!(
        "{base}/{}.{extension}.diff",
        slug_component(&mode.field_name(unit_name))
    );
    let mut block = match verdict {
        SemanticVerdict::Added => Block::one_sided(&path, true, None),
        SemanticVerdict::Removed => Block::one_sided(&path, false, None),
        _ => Block::file(&path),
    };
    block.hunks = hunks;
    block
}

/// A unit that produced no view at all still needs a virtual file once something else in the
/// same script is already on screen — otherwise the unit silently disappears from the
/// projection while the report still counts it as changed.
fn empty_unit_block(base: &str, unit: &UnitDiff, mode: TextMode) -> Block {
    let path = format!(
        "{base}/{}.diff",
        slug_component(&mode.field_name(&unit.name))
    );
    let label = verdict_label(unit.verdict);
    let name = mode.field_name(&unit.name);
    let line = (
        if matches!(unit.verdict, SemanticVerdict::Removed) {
            '-'
        } else {
            '+'
        },
        format!("unit: {name} ({label}) (source hunks unavailable or filtered)"),
    );
    let mut block = match unit.verdict {
        SemanticVerdict::Added => Block::one_sided(&path, true, None),
        SemanticVerdict::Removed => Block::one_sided(&path, false, None),
        _ => Block::file(&path),
    };
    block.hunks = vec![whole_block_hunk(vec![line], Some(format!("{name} [{label}]")))];
    block
}

/// The directory holding one script's files under `scripts/`: an AS3 full name becomes a
/// slash path (`com.example.Main` is `com/example/Main`), an AS1/2 export path keeps its own
/// slash structure under `as2/` (`frame_1/DoAction` is `as2/frame_1/DoAction`).
fn key_base(language: ScriptLanguage, key: &str) -> String {
    match language {
        ScriptLanguage::As3 => format!("scripts/{}", fqn_to_slash(key)),
        ScriptLanguage::As2 => format!("scripts/as2/{}", path_slug(key)),
    }
}

/// An AS3 full name as a slash path, excluding its DoABC2 tag and duplicate suffix.
fn fqn_to_slash(fqn: &str) -> String {
    let suffix = fqn
        .find(" [")
        .or_else(|| fqn.rfind(" #"))
        .unwrap_or(fqn.len());
    let mut parts = fqn[..suffix]
        .split('.')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if let Some(last) = parts.last_mut() {
        last.push_str(&fqn[suffix..]);
    }
    parts
        .iter()
        .map(|part| slug_component(part))
        .collect::<Vec<_>>()
        .join("/")
}

/// Preserve readable path components while preventing traversal and Windows device aliases.
/// Each component goes through the same filename sanitization as unit/asset slugs so illegal
/// Windows characters (`: * ? < > |`), control characters, trailing dots/spaces and reserved
/// device names can never reach a projected path.
fn path_slug(key: &str) -> String {
    let normalized = normalize_path(key);
    let parts: Vec<String> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .map(path_component)
        .collect();
    if parts.is_empty() {
        "_".to_owned()
    } else {
        parts.join("/")
    }
}

/// One readable path component: Windows-illegal characters, control characters and path
/// separators fold to `_`, trailing dots/spaces are trimmed, and Windows device names get a
/// leading `_`. Interior spaces stay readable (unlike unit slugs).
fn path_component(part: &str) -> String {
    let sanitized = sanitize_component(part, false);
    let safe = sanitized.trim_end_matches([' ', '.']);
    if safe.is_empty() || is_reserved_windows_name(&safe.to_ascii_uppercase()) {
        format!("_{safe}")
    } else {
        safe.to_owned()
    }
}

/// One path component safe for the virtual tree.
fn slug_component(component: &str) -> String {
    let mut slug = sanitize_component(component, true);
    if slug.ends_with('.') {
        slug = slug.trim_end_matches('.').to_owned() + "_";
    }
    if slug.is_empty() || is_reserved_windows_name(&slug.to_ascii_uppercase()) {
        slug.insert(0, '_');
    }
    slug
}

/// Fold characters Windows or the virtual tree cannot carry in a path component to `_`.
fn sanitize_component(component: &str, spaces: bool) -> String {
    component
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '<' | '>' | '|' => '_',
            ' ' if spaces => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect()
}

fn normalize_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let mut components: Vec<&str> = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            p => components.push(p),
        }
    }
    components.join("/")
}
/// One virtual path as git spells it: normalized (`\\` becomes `/`, `.` components drop,
/// `..` pops, consecutive and leading slashes collapse), then C-style quoted as a whole when
/// it holds a space, a quote, a backslash, a control character, or anything non-ASCII.
fn git_path(path: &str) -> String {
    let normalized = normalize_path(path);
    let needs_quotes = normalized.is_empty()
        || normalized
            .chars()
            .any(|c| c == ' ' || c == '"' || c == '\\' || c.is_control() || !c.is_ascii());
    if needs_quotes {
        format!("\"{}\"", c_escape(&normalized))
    } else {
        normalized
    }
}

/// The inside of a C-style quoted path: `"` and `\` get backslash escapes, the seven
/// named control characters use their letter escapes, and every other control character or
/// non-ASCII byte is spelled `\NNN` in three-digit octal, byte by byte.
fn c_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{b}' => out.push_str("\\v"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() || !c.is_ascii() => {
                for byte in c.to_string().as_bytes() {
                    out.push_str(&format!("\\{byte:03o}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests;
