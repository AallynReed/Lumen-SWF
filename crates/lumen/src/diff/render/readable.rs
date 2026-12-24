//! The report and DIFF renderers: JSON, stat, and the unified `+ / -` output, plus the
//! report-driven text cleanup that semantic mode applies to ActionScript-facing text.

use std::io::{self, Write};

use serde::Serialize;

use super::super::{
    AbcMetaChange, AssetChange, BindingChange, CodeViewKind, DiffReport, FallbackReason,
    FieldChange, ImageDiff, RenderOptions, ReportMode, ScriptChange, ScriptDiff, ScriptLanguage,
    SemanticSummary, SemanticVerdict, TextHunk, UnitDiff,
};
use super::common::{
    field_lines, footer_tip_command, footer_tip_line, inspect_target_command, line_counts,
    title_suffix, unique_hint_method, unit_class, view_label, view_lines_with,
    whole_script_cleanups, whole_script_hunk_lines_prepared, write_frame_event_shifts,
    write_summary, HintSides, HintTarget, ViewCleanup,
};
use super::style::{id, percent, plain, short_hash, DigestStyle};
use super::text::{readable_namespace_qualifiers, TextMode};

/// The `--format json` envelope: the version tag first, then the run's mode and whether
/// hunks were computed, the derived semantic summary, then every field of the report
/// flattened beside them. Flattening keeps the report's own field names (`summary`,
/// `header`, `swf`, `bindings`, `abc`, `assets`, `scripts`, `warnings`, `incomplete`) so
/// consumers can address parts directly.
#[derive(Serialize)]
struct JsonEnvelope<'a> {
    schema_version: u32,
    mode: ReportMode,
    include_hunks: bool,
    semantic_summary: SemanticSummary,
    #[serde(flatten)]
    report: &'a DiffReport,
}

pub(crate) fn format_json(
    report: &DiffReport,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> io::Result<()> {
    let envelope = JsonEnvelope {
        schema_version: super::super::JSON_SCHEMA_VERSION,
        mode: report.mode,
        include_hunks: report.include_hunks,
        semantic_summary: report.semantic_summary(opts.summary_limit),
        report,
    };
    serde_json::to_writer_pretty(&mut *out, &envelope)?;
    writeln!(out)
}

pub(crate) fn format_stat(
    report: &DiffReport,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> io::Result<()> {
    write_summary(report, out)?;
    if !report.warnings.is_empty() {
        writeln!(out, "# Warnings: {}", report.warnings.len())?;
    }
    if !report.incomplete.is_empty() {
        writeln!(
            out,
            "# Incomplete: {} uncomparable script{}",
            report.incomplete.len(),
            if report.incomplete.len() == 1 {
                ""
            } else {
                "s"
            }
        )?;
    }
    write_semantic_summary(report, opts.summary_limit, out)
}

/// The derived semantic overview: a `# Changes` count line, then one block per non-empty
/// group with deterministic representative entries and a "... and M more" tail when capped.
fn write_semantic_summary(
    report: &DiffReport,
    limit: usize,
    out: &mut dyn Write,
) -> io::Result<()> {
    let summary = report.semantic_summary(limit);
    if summary.groups.is_empty() {
        return Ok(());
    }
    // The overview prints the same structure field keys as the `[scripts]` body, so semantic
    // mode cleans those script/ABC descriptor groups the same way. Header, SWF, user metadata,
    // assets, and bindings carry free text that merely looks like a descriptor and must stay
    // verbatim; a p-code report keeps every descriptor everywhere.
    let mode = TextMode::for_report(report);
    let descriptor_groups = semantic_summary_descriptor_groups(report, &summary);
    let counts = summary
        .groups
        .iter()
        .map(|group| {
            let label = if group.total == 1 {
                group.label.strip_suffix('s').unwrap_or(&group.label)
            } else {
                group.label.as_str()
            };
            format!("{} {}", group.total, label)
        })
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(out, "# Changes: {counts}")?;
    for (group, descriptor_group) in summary.groups.iter().zip(descriptor_groups) {
        writeln!(out, "    {} ({})", group.label, group.total)?;
        // Structure field keys and unit names can carry ABC namespace descriptors
        // (`trait _x [PrivateNamespace(null,"4")] (slot)` or `ProtectedNamespace(...)::run`).
        // Only script and ABC groups are cleaned; free-text groups keep their literal text.
        for entry in &group.entries {
            let entry = plain(entry);
            if mode.is_semantic() && descriptor_group {
                writeln!(out, "      {}", readable_namespace_qualifiers(&entry))?;
            } else {
                writeln!(out, "      {entry}")?;
            }
        }
        let shown = group.entries.len();
        if group.total > shown {
            writeln!(out, "      ... and {} more", group.total - shown)?;
        }
    }
    Ok(())
}

/// Which semantic-summary groups hold script/ABC descriptor text that semantic cleanup may
/// simplify. `SemanticSummary` groups are emitted in a fixed order: header, swf, bindings,
/// abc, asset groups, script slots, shifted frame events. Asset groups can share the labels
/// `added scripts` / `removed scripts`, so they are classified by their position and count
/// rather than by label alone.
fn semantic_summary_descriptor_groups(report: &DiffReport, summary: &SemanticSummary) -> Vec<bool> {
    let groups = &summary.groups;
    let mut flags = vec![false; groups.len()];
    let mut at = 0usize;
    for fixed in ["header changes", "swf changes", "binding changes", "abc changes"] {
        if at < groups.len() && groups[at].label == fixed {
            flags[at] = fixed == "abc changes";
            at += 1;
        }
    }
    let mut asset_keys: Vec<(u8, u8)> = report
        .assets
        .iter()
        .map(|asset| {
            let ordinal = match &asset.change {
                AssetChange::Added { .. } => 0,
                AssetChange::Removed { .. } => 1,
                AssetChange::Modified { .. } => 2,
                AssetChange::Renamed { .. } => 4,
                AssetChange::IdShifted { .. } => 5,
            };
            (asset.kind as u8, ordinal)
        })
        .collect();
    asset_keys.sort_unstable();
    asset_keys.dedup();
    for asset_group in 0..asset_keys.len() {
        if at + asset_group < groups.len() {
            flags[at + asset_group] = false;
        }
    }
    at += asset_keys.len();
    while at < groups.len() {
        flags[at] = matches!(
            groups[at].label.as_str(),
            "added scripts"
                | "removed scripts"
                | "added methods"
                | "removed methods"
                | "changed methods"
                | "changed structure"
                | "metadata only"
                | "non-semantic"
                | "shifted frame events"
        );
        at += 1;
    }
    flags
}

/// The unified renderer: the stat block first, then one section per compared kind.
///
/// Presentation lives entirely here: `opts` carries the summary cap and the labels the hints
/// name the inputs by, while [`TextMode`] decides whether ActionScript-facing text is cleaned
/// up or printed verbatim. Output is plain text on every path — no ANSI escapes are ever
/// emitted — and the report itself is only ever read.
pub(crate) fn format_unified(
    report: &DiffReport,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> io::Result<()> {
    let mut out = out as &mut dyn Write;
    let mode = TextMode::for_report(report);
    format_stat(report, out, opts)?;
    if !report.header.is_empty() {
        writeln!(out, "\n[header]")?;
        write_fields(&report.header, &mut out, TextMode::Raw, DigestStyle::Full)?;
    }
    if !report.swf.is_empty() {
        writeln!(out, "\n[swf]")?;
        write_fields(&report.swf, &mut out, TextMode::Raw, DigestStyle::Full)?;
    }
    if !report.bindings.is_empty() {
        writeln!(out, "\n[bindings]")?;
    }
    for binding in &report.bindings {
        let kind = binding.kind.short_name();
        let name = plain(&binding.name);
        match &binding.change {
            BindingChange::Added { target } => {
                writeln!(out, "+ {kind} {name} -> {}", plain(target))?;
            }
            BindingChange::Removed { target } => {
                writeln!(out, "- {kind} {name} -> {}", plain(target))?;
            }
            BindingChange::Modified {
                old_target,
                new_target,
            } => {
                writeln!(
                    out,
                    "~ {kind} {name}: {} -> {}",
                    plain(old_target),
                    plain(new_target)
                )?;
            }
        }
    }
    if !report.abc.is_empty() {
        writeln!(out, "\n[abc]")?;
    }
    for abc in &report.abc {
        let loc = plain(&abc.location);
        match &abc.change {
            AbcMetaChange::Added { details } => {
                writeln!(out, "+ abc {loc}")?;
                for field in details {
                    writeln!(
                        out,
                        "+ {}: {}",
                        plain(&field.field),
                        TextMode::Raw.field(&field.field, &field.new, DigestStyle::Full)
                    )?;
                }
            }
            AbcMetaChange::Removed { details } => {
                writeln!(out, "- abc {loc}")?;
                for field in details {
                    writeln!(
                        out,
                        "- {}: {}",
                        plain(&field.field),
                        TextMode::Raw.field(&field.field, &field.old, DigestStyle::Full)
                    )?;
                }
            }
            AbcMetaChange::Modified { details } => {
                writeln!(out, "~ abc {loc}")?;
                write_fields(details, &mut out, TextMode::Raw, DigestStyle::Full)?;
            }
        }
    }
    if !report.assets.is_empty() {
        writeln!(out, "\n[assets]")?;
    }
    for asset in &report.assets {
        let kind = asset.kind.dir();
        let key = plain(&asset.key);
        match &asset.change {
            AssetChange::Added {
                new_id,
                new_hash,
                new_bytes,
            } => {
                writeln!(
                    out,
                    "+ {kind} {key} ({} bytes, blake3 {}, id {})",
                    new_bytes,
                    short_hash(&plain(new_hash)),
                    id(*new_id)
                )?;
            }
            AssetChange::Removed {
                old_id,
                old_hash,
                old_bytes,
            } => {
                writeln!(
                    out,
                    "- {kind} {key} ({} bytes, blake3 {}, id {})",
                    old_bytes,
                    short_hash(&plain(old_hash)),
                    id(*old_id)
                )?;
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
                writeln!(out, "~ {kind} {key}")?;
                writeln!(
                    out,
                    "- {} bytes, blake3 {}, id {}",
                    old_bytes,
                    short_hash(&plain(old_hash)),
                    id(*old_id)
                )?;
                writeln!(
                    out,
                    "+ {} bytes, blake3 {}, id {}",
                    new_bytes,
                    short_hash(&plain(new_hash)),
                    id(*new_id)
                )?;
                write_fields(details, &mut out, TextMode::Raw, DigestStyle::Short)?;
                write_hunks(text_hunks, &mut out, TextMode::Raw, None)?;
                write_image(image.as_ref(), &mut out)?;
            }
            AssetChange::IdShifted {
                old_id,
                new_id,
                hash,
            } => {
                writeln!(
                    out,
                    "~ {kind} {key} (id {old_id} -> {new_id}, blake3 {})",
                    short_hash(&plain(hash))
                )?;
            }
            AssetChange::Renamed {
                old_key,
                new_key,
                old_id,
                new_id,
                hash,
                bytes,
            } => {
                // One line, both keys: the payload is byte-identical, so a two-line
                // `-`/`+` pair would only restate the same digest twice.
                let id_text = if old_id == new_id {
                    id(*old_id)
                } else {
                    format!("{} -> {}", id(*old_id), id(*new_id))
                };
                writeln!(
                    out,
                    "> {kind} {} -> {} ({bytes} bytes, blake3 {}, id {id_text})",
                    plain(old_key),
                    plain(new_key),
                    short_hash(&plain(hash))
                )?;
            }
        }
    }
    if !report.scripts.is_empty() {
        writeln!(out, "\n[scripts]")?;
        write_scripts(report, &mut out, mode, opts)?;
    }
    if !report.incomplete.is_empty() {
        writeln!(out, "\n[incomplete]")?;
        for entry in &report.incomplete {
            let bytes = match entry.raw_bytes_differ {
                Some(true) => "raw bytes differ",
                Some(false) => "raw bytes identical",
                None => "raw bytes unavailable on one side",
            };
            writeln!(
                out,
                "! {} {}: {} ({})",
                plain(&entry.side),
                plain(&entry.location),
                plain(&entry.reason),
                bytes
            )?;
        }
    }
    if !report.warnings.is_empty() {
        writeln!(out, "\n[warnings]")?;
        for warning in &report.warnings {
            writeln!(out, "{}", plain(warning))?;
        }
    }
    Ok(())
}

/// The `[scripts]` section: one buffered block per script, a blank line between consecutive
/// blocks, and at most one closing hint. Buffering is what makes the visual separation
/// possible without threading state through every write of a script body.
fn write_scripts(
    report: &DiffReport,
    out: &mut impl Write,
    mode: TextMode,
    opts: &RenderOptions,
) -> io::Result<()> {
    let mut emitted = false;
    let mut emitted_hints = Vec::new();
    for script in &report.scripts {
        let block = render_script(script, mode, opts)?;
        if block.bytes.is_empty() {
            continue;
        }
        if emitted {
            writeln!(out)?;
        }
        out.write_all(&block.bytes)?;
        emitted = true;
        emitted_hints.extend(block.emitted_hints);
    }
    // Suppress the closing tip only when a per-unit hint already printed the exact same inspect
    // command; otherwise keep the footer so other units or the opposite side are not hidden.
    if let Some(cmd) = footer_tip_command(report, opts) {
        if !emitted_hints.iter().any(|hint| hint == &cmd) {
            writeln!(out, "{}", footer_tip_line(&cmd))?;
        }
    }
    Ok(())
}

/// One script's rendered block and any per-unit inspect commands it already emitted.
struct ScriptBlock {
    bytes: Vec<u8>,
    emitted_hints: Vec<String>,
}

fn render_script(
    script: &ScriptDiff,
    mode: TextMode,
    opts: &RenderOptions,
) -> io::Result<ScriptBlock> {
    let mut bytes = Vec::new();
    let language = match script.language {
        ScriptLanguage::As2 => "as2",
        ScriptLanguage::As3 => "as3",
    };
    // The descriptor cleanup is ABC-specific: AS2 units are verbatim source text, so a literal
    // such as `trace("[flags 00]")` must survive untouched.
    let mode = match script.language {
        ScriptLanguage::As2 => TextMode::Raw,
        ScriptLanguage::As3 => mode,
    };
    let key = plain(&script.key);
    let (structure, units) = match &script.change {
        ScriptChange::Added { hunks } => {
            writeln!(bytes, "+ {language} {key}")?;
            write_whole_script_hunks(hunks, &mut bytes, mode)?;
            return Ok(ScriptBlock {
                bytes,
                emitted_hints: Vec::new(),
            });
        }
        ScriptChange::Removed { hunks } => {
            writeln!(bytes, "- {language} {key}")?;
            write_whole_script_hunks(hunks, &mut bytes, mode)?;
            return Ok(ScriptBlock {
                bytes,
                emitted_hints: Vec::new(),
            });
        }
        ScriptChange::Modified { structure, units } => {
            writeln!(bytes, "~ {language} {key}")?;
            (structure, units)
        }
        ScriptChange::Renamed {
            old_key,
            new_key,
            similarity_bps,
            structure,
            units,
        } => {
            writeln!(
                bytes,
                "> {language} {} -> {} (rename match {})",
                plain(old_key),
                plain(new_key),
                percent(*similarity_bps)
            )?;
            (structure, units)
        }
    };
    write_frame_event_shifts(script, &mut bytes)?;
    write_fields(structure, &mut bytes, mode, DigestStyle::Full)?;
    let mut emitted_hints = Vec::new();
    for unit in units {
        write!(bytes, "  {} (", mode.field_name(&unit.name))?;
        match unit.verdict {
            SemanticVerdict::Added => write!(bytes, "added")?,
            SemanticVerdict::Removed => write!(bytes, "removed")?,
            SemanticVerdict::NonSemantic => write!(bytes, "non-semantic")?,
            SemanticVerdict::Changed {
                signature,
                metadata,
                body,
            } => {
                let changed = [
                    (signature, "signature"),
                    (metadata, "metadata"),
                    (body, "body"),
                ];
                write!(
                    bytes,
                    "{} changed",
                    changed
                        .into_iter()
                        .filter_map(|(yes, label)| yes.then_some(label))
                        .collect::<Vec<_>>()
                        .join(", ")
                )?;
            }
        }
        writeln!(bytes, ")")?;
        if let Some(hint) = write_inspect_hint(script, unit, &mut bytes, opts)? {
            emitted_hints.push(hint);
        }
        for view in &unit.views {
            let (label, _) = view_label(view.kind);
            write!(bytes, "    {label}")?;
            write!(bytes, "{}", title_suffix(view))?;
            writeln!(bytes)?;
            write_hunks(&view.hunks, &mut bytes, mode, Some(view.kind))?;
        }
    }
    Ok(ScriptBlock {
        bytes,
        emitted_hints,
    })
}

/// The per-unit inspect hint. A unit that fell back to p-code keeps its own line here,
/// pairing the degraded side's file label and class key according to the unit's verdict and
/// script rename status.
fn write_inspect_hint(
    script: &ScriptDiff,
    unit: &UnitDiff,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> io::Result<Option<String>> {
    if script.language != ScriptLanguage::As3 {
        return Ok(None);
    }
    let (mut old_fallback, mut new_fallback) = (false, false);
    for reason in unit.views.iter().filter_map(|view| view.fallback) {
        match reason {
            FallbackReason::OldDegraded => old_fallback = true,
            FallbackReason::NewDegraded => new_fallback = true,
            FallbackReason::BothDegraded | FallbackReason::PrintPanic => {
                old_fallback = true;
                new_fallback = true;
            }
        }
    }
    if !old_fallback && !new_fallback {
        return Ok(None);
    }
    let (old_key, new_key, units) = match &script.change {
        ScriptChange::Modified { units, .. } => {
            (script.key.as_str(), script.key.as_str(), units.as_slice())
        }
        ScriptChange::Renamed {
            old_key,
            new_key,
            units,
            ..
        } => (old_key.as_str(), new_key.as_str(), units.as_slice()),
        ScriptChange::Added { .. } | ScriptChange::Removed { .. } => return Ok(None),
    };
    let Some(method) = unique_hint_method(unit, units) else {
        return Ok(None);
    };
    let target = match unit.verdict {
        SemanticVerdict::Added => {
            let Some(new_class) = unit_class(new_key, &unit.name) else {
                return Ok(None);
            };
            HintTarget {
                old_class: "",
                new_class,
                method,
                sides: HintSides::NewOnly,
            }
        }
        SemanticVerdict::Removed => {
            let Some(old_class) = unit_class(old_key, &unit.name) else {
                return Ok(None);
            };
            HintTarget {
                old_class,
                new_class: "",
                method,
                sides: HintSides::OldOnly,
            }
        }
        SemanticVerdict::Changed { .. } | SemanticVerdict::NonSemantic => {
            match (old_fallback, new_fallback) {
                (true, true) => {
                    let Some((old_class, new_class)) =
                        unit_class(old_key, &unit.name).zip(unit_class(new_key, &unit.name))
                    else {
                        return Ok(None);
                    };
                    HintTarget {
                        old_class,
                        new_class,
                        method,
                        sides: HintSides::Both,
                    }
                }
                (true, false) => {
                    let Some(old_class) = unit_class(old_key, &unit.name) else {
                        return Ok(None);
                    };
                    HintTarget {
                        old_class,
                        new_class: "",
                        method,
                        sides: HintSides::OldOnly,
                    }
                }
                (false, true) => {
                    let Some(new_class) = unit_class(new_key, &unit.name) else {
                        return Ok(None);
                    };
                    HintTarget {
                        old_class: "",
                        new_class,
                        method,
                        sides: HintSides::NewOnly,
                    }
                }
                (false, false) => return Ok(None),
            }
        }
    };
    let Some(cmd) = inspect_target_command(&target, opts) else {
        return Ok(None);
    };
    writeln!(out, "    # inspect (POSIX sh / Git Bash): {cmd}")?;
    Ok(Some(cmd))
}

fn write_fields(
    fields: &[FieldChange],
    out: &mut dyn Write,
    mode: TextMode,
    digests: DigestStyle,
) -> io::Result<()> {
    for (prefix, text) in field_lines(fields, mode, digests) {
        // A one-sided change prints only the side that exists in both semantic and raw modes,
        // avoiding a fabricated empty line for an added or removed field.
        writeln!(out, "{prefix} {text}")?;
    }
    Ok(())
}

/// The decoded image comparison of one changed bitmap, nested under its asset entry. The
/// line never repeats the encoded sizes above it; it says only what the bytes cannot: the
/// decoded dimensions, whether the pixels are identical across a re-encode, and how much of
/// the image actually changed when the sizes line up.
fn write_image(image: Option<&ImageDiff>, out: &mut dyn Write) -> io::Result<()> {
    let Some(image) = image else { return Ok(()) };
    let (old_width, old_height) = image.old_dimensions;
    let (new_width, new_height) = image.new_dimensions;
    if (old_width, old_height) != (new_width, new_height) {
        writeln!(
            out,
            "  image: {old_width}x{old_height} -> {new_width}x{new_height} (dimensions changed)"
        )?;
    } else if image.pixel_equal {
        writeln!(out, "  image: {old_width}x{old_height} (pixels identical)")?;
    } else if let (Some(changed), Some(total), Some(ratio_bps)) = (
        image.changed_pixels,
        image.total_pixels,
        image.changed_ratio_bps,
    ) {
        writeln!(
            out,
            "  image: {old_width}x{old_height} ({changed}/{total} pixels changed, {:.2}%)",
            f64::from(ratio_bps) / 100.0
        )?;
    } else {
        writeln!(out, "  image: {old_width}x{old_height}")?;
    }
    Ok(())
}

/// One view's hunks. A decompiled AS body and a raw p-code body are verbatim text: a string
/// literal that happens to contain `QName(...)` or `[flags 00]` must not be rewritten, while
/// the synthetic `signature ...` / `metadata ...` header lines prepended to the view still
/// receive semantic descriptor cleanup. Only a normalized p-code body is cleaned on every line.
fn write_hunks(
    hunks: &[TextHunk],
    out: &mut dyn Write,
    mode: TextMode,
    kind: Option<CodeViewKind>,
) -> io::Result<()> {
    let verbatim_body = matches!(kind, Some(CodeViewKind::As | CodeViewKind::RawPcode));
    let cleanup = ViewCleanup::for_view_hunks(hunks, verbatim_body, mode);
    for h in hunks {
        write!(
            out,
            "@@ -{},{} +{},{} @@",
            h.old_start, h.old_lines, h.new_start, h.new_lines
        )?;
        if let Some(note) = &h.header_note {
            write!(out, " {}", mode.field_name(note))?;
        }
        writeln!(out)?;
        let body = view_lines_with(h, verbatim_body, mode, &cleanup);
        for (prefix, text) in body {
            writeln!(out, "{prefix}{text}")?;
        }
    }
    Ok(())
}

/// The body of an added or removed script: structure fields and unit hunks flattened into one
/// list of one-sided lines. In a semantic report the two lines that carry no information — an
/// empty `implements` value and an initializer hunk whose body is only the default
/// `() -> *` signature — are dropped, and the hunk counts are recomputed so they still
/// describe what is printed.
fn write_whole_script_hunks(
    hunks: &[TextHunk],
    out: &mut dyn Write,
    mode: TextMode,
) -> io::Result<()> {
    let cleanups = whole_script_cleanups(hunks, mode);
    let prepared: Vec<(Option<Vec<(char, String)>>, bool, &TextHunk)> = hunks
        .iter()
        .zip(&cleanups)
        .map(|(hunk, cleanup)| {
            let (lines, filtered) = whole_script_hunk_lines_prepared(hunk, mode, cleanup);
            (lines, filtered, hunk)
        })
        .collect();
    // Filtering semantic lines shrinks the printed virtual file; recompute the following
    // one-sided hunk starts from printed line counts instead of keeping overlapping report
    // coordinates. Without filtering, report starts remain the contract.
    let filtered = mode.is_semantic() && prepared.iter().any(|(_, filtered, _)| *filtered);
    let (mut old_next, mut new_next) = (1usize, 1usize);
    for (body, _, hunk) in prepared {
        let Some(body) = body else {
            continue;
        };
        let (old_lines, new_lines) = line_counts(&body);
        let (old_start, new_start) = if mode.is_semantic() {
            if filtered {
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
                (hunk.old_start, hunk.new_start)
            }
        } else {
            (hunk.old_start, hunk.new_start)
        };
        let (old_lines, new_lines) = if mode.is_semantic() {
            (old_lines, new_lines)
        } else {
            (hunk.old_lines, hunk.new_lines)
        };
        write!(
            out,
            "@@ -{},{} +{},{} @@",
            old_start, old_lines, new_start, new_lines
        )?;
        if let Some(note) = &hunk.header_note {
            write!(out, " {}", mode.field_name(note))?;
        }
        writeln!(out)?;
        for (prefix, text) in &body {
            writeln!(out, "{prefix}{text}")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{
        AssetChange, AssetDiff, BindingChange, BindingDiff, BindingKind, CodeViewDiff,
        CodeViewKind, DiffLine, FieldChange, ScriptChange, ScriptDiff, ScriptLanguage,
        SemanticVerdict, TextHunk, UnitDiff,
    };
    use crate::export::Kind;

    fn field(name: &str, old: &str, new: &str) -> FieldChange {
        FieldChange {
            field: name.into(),
            old: old.into(),
            new: new.into(),
        }
    }

    fn hunk(
        old_start: usize,
        old_lines: usize,
        new_start: usize,
        new_lines: usize,
        note: Option<&str>,
        lines: Vec<DiffLine>,
    ) -> TextHunk {
        TextHunk {
            old_start,
            old_lines,
            new_start,
            new_lines,
            header_note: note.map(str::to_owned),
            lines,
        }
    }

    fn render(report: &DiffReport) -> String {
        let mut text = Vec::new();
        format_unified(report, &mut text, &RenderOptions::default()).unwrap();
        String::from_utf8(text).unwrap()
    }

    #[test]
    fn semantic_summary_cleans_script_descriptors_only_and_keeps_free_text_verbatim() {
        let literal = "user ProtectedNamespace(\"p\")::value [PrivateNamespace(null,\"4\")]";
        let report = DiffReport {
            mode: ReportMode::Semantic,
            header: vec![field("metadata", "old", literal)],
            swf: vec![field("dc:title", "old", literal)],
            bindings: vec![BindingDiff {
                kind: BindingKind::DocumentClass,
                name: literal.into(),
                change: BindingChange::Added {
                    target: literal.into(),
                },
            }],
            assets: vec![
                AssetDiff {
                    kind: Kind::Images,
                    key: literal.into(),
                    change: AssetChange::Added {
                        new_id: Some(1),
                        new_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                        new_bytes: 4,
                    },
                },
                AssetDiff {
                    // Same `added scripts` label as a script-slot group; must still stay raw.
                    kind: Kind::Scripts,
                    key: literal.into(),
                    change: AssetChange::Added {
                        new_id: Some(2),
                        new_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                        new_bytes: 4,
                    },
                },
            ],
            scripts: vec![ScriptDiff {
                key: "demo.Example".into(),
                language: ScriptLanguage::As3,
                change: ScriptChange::Modified {
                    structure: vec![field(
                        "trait _x [PrivateNamespace(null,\"4\")] (slot)",
                        "QName(PrivateNamespace(null,\"4\"),\"_x\") slot",
                        "QName(PrivateNamespace(null,\"4\"),\"_x\") const",
                    )],
                    units: Vec::new(),
                },
                frame_event_shifts: Vec::new(),
            }],
            ..DiffReport::default()
        };
        let mut text = Vec::new();
        format_stat(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        // Header, SWF user metadata, binding, and asset free text survive byte for byte.
        assert!(text.contains(&format!("metadata: old -> {literal}")), "{text}");
        assert!(text.contains(&format!("dc:title: old -> {literal}")), "{text}");
        assert!(text.contains(&format!("docclass {literal}")), "{text}");
        assert!(
            text.matches(&format!("      {literal}\n")).count() >= 2,
            "both asset entries must stay raw: {text}"
        );
        // Script structure field is a descriptor and is cleaned.
        assert!(text.contains("trait _x [private] (slot)"), "{text}");
        assert!(!text.contains("demo.Example trait _x [PrivateNamespace"), "{text}");
    }

    #[test]
    fn unified_added_script_recomputes_starts_after_semantic_line_filtering() {
        let report = DiffReport {
            mode: ReportMode::Semantic,
            scripts: vec![ScriptDiff {
                key: "demo.Added".into(),
                language: ScriptLanguage::As3,
                change: ScriptChange::Added {
                    hunks: vec![
                        hunk(
                            0,
                            0,
                            1,
                            2,
                            Some("structure"),
                            vec![
                                DiffLine::Insert("implements: ".into()),
                                DiffLine::Insert("implements: IFoo".into()),
                            ],
                        ),
                        hunk(
                            0,
                            0,
                            3,
                            1,
                            Some("run [normalized p-code]"),
                            vec![DiffLine::Insert("QName(PackageNamespace(\"demo\"),\"run\")".into())],
                        ),
                    ],
                },
                frame_event_shifts: Vec::new(),
            }],
            ..DiffReport::default()
        };
        let text = render(&report);
        assert!(text.contains("@@ -0,0 +1,1 @@ structure"), "{text}");
        assert!(
            text.contains("@@ -0,0 +2,1 @@ run [normalized p-code]"),
            "{text}"
        );
        assert!(
            !text.lines().any(|line| line.trim_end() == "+implements:"),
            "{text}"
        );
        assert!(!text.contains("@@ -0,0 +3,"), "{text}");
    }

    #[test]
    fn unified_view_keeps_colliding_namespaces_across_hunks() {
        let line_ns4 = "trait _x [PrivateNamespace(null,\"4\")] (slot): QName(PrivateNamespace(null,\"4\"),\"_x\") slot";
        let line_ns5 = "trait _x [PrivateNamespace(null,\"5\")] (slot): QName(PrivateNamespace(null,\"5\"),\"_x\") slot";
        let report = DiffReport {
            mode: ReportMode::Semantic,
            scripts: vec![ScriptDiff {
                key: "demo.Example".into(),
                language: ScriptLanguage::As3,
                change: ScriptChange::Modified {
                    structure: Vec::new(),
                    units: vec![UnitDiff {
                        name: "run".into(),
                        verdict: SemanticVerdict::Changed {
                            signature: false,
                            metadata: false,
                            body: true,
                        },
                        views: vec![CodeViewDiff {
                            kind: CodeViewKind::NormalizedPcode,
                            fallback: None,
                            pcode_similarity_bps: None,
                            hunks: vec![
                                hunk(
                                    1,
                                    1,
                                    1,
                                    1,
                                    None,
                                    vec![DiffLine::Delete(line_ns4.into())],
                                ),
                                hunk(
                                    2,
                                    1,
                                    2,
                                    1,
                                    None,
                                    vec![DiffLine::Insert(line_ns5.into())],
                                ),
                            ],
                        }],
                    }],
                },
                frame_event_shifts: Vec::new(),
            }],
            ..DiffReport::default()
        };
        let text = render(&report);
        assert!(text.contains(&format!("-{line_ns4}\n")), "{text}");
        assert!(text.contains(&format!("+{line_ns5}\n")), "{text}");
        assert!(!text.contains("[private]"), "{text}");
    }

    #[test]
    fn stat_reports_the_same_warning_count_as_unified() {
        let report = DiffReport {
            warnings: vec!["old 0 DefineText: text unavailable".into(), "new 0 DefineText: text unavailable".into()],
            ..DiffReport::default()
        };
        let mut stat = Vec::new();
        format_stat(&report, &mut stat, &RenderOptions::default()).unwrap();
        let stat = String::from_utf8(stat).unwrap();
        assert!(stat.contains("# Warnings: 2"), "{stat}");
        let unified = render(&report);
        assert!(unified.contains("[warnings]"), "{unified}");
        for warning in &report.warnings {
            assert!(unified.contains(warning), "{unified}");
        }
    }
}
