//! Report presentation shared by the readable and virtual-git projections.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use super::super::{
    CodeViewDiff, CodeViewKind, DiffLine, DiffReport, FieldChange, FrameEventShift, RenderOptions,
    ScriptChange, ScriptDiff, ScriptLanguage, SemanticVerdict, TextHunk,
};
use super::style::{percent, plain, DigestStyle};
use super::text::TextMode;

pub(super) const DEFAULT_OLD_LABEL: &str = "OLD.swf";
pub(super) const DEFAULT_NEW_LABEL: &str = "NEW.swf";

pub(super) fn write_summary(report: &DiffReport, out: &mut dyn Write) -> io::Result<()> {
    let s = &report.summary;
    writeln!(
        out,
        "# Summary: {} added, {} removed, {} modified, {} renamed, {} non-semantic suppressed, {} p-code fallbacks",
        s.added, s.removed, s.modified, s.renamed, s.non_semantic_suppressed, s.fallback_to_pcode
    )
}

pub(super) fn frame_shift_line(shift: &FrameEventShift) -> String {
    let mut line = format!(
        "frame event {}: {} -> {}",
        plain(&shift.class),
        shift.old_frame,
        shift.new_frame
    );
    if let Some(rate_8_8) = shift.root_frame_rate.filter(|&rate| rate != 0) {
        let rate = f64::from(rate_8_8) / 256.0;
        let seconds = f64::from(shift.new_frame.abs_diff(shift.old_frame)) / rate;
        line.push_str(&format!(" (~{seconds:.3}s @ {rate:.2}fps root timeline)"));
    }
    if !shift.method.is_empty() {
        line.push_str(&format!(" [{}]", plain(&shift.method)));
    }
    line
}

pub(super) fn write_frame_event_shifts(script: &ScriptDiff, out: &mut dyn Write) -> io::Result<()> {
    for shift in &script.frame_event_shifts {
        writeln!(out, "{}", frame_shift_line(shift))?;
    }
    Ok(())
}

pub(super) fn view_label(kind: CodeViewKind) -> (&'static str, &'static str) {
    match kind {
        CodeViewKind::As => ("as", "as"),
        CodeViewKind::NormalizedPcode => ("normalized p-code", "pcode"),
        CodeViewKind::RawPcode => ("raw p-code", "pcode"),
    }
}

pub(super) fn view_title(
    name: &str,
    verdict: SemanticVerdict,
    view: &CodeViewDiff,
    mode: TextMode,
) -> String {
    let (label, _) = view_label(view.kind);
    let mut title = title_suffix(view);
    // A view kept only because its unit could not be judged semantically says so on the hunk
    // title, so a reader is not left guessing why the body is p-code rather than source.
    if matches!(verdict, SemanticVerdict::NonSemantic) {
        title.push_str(" (non-semantic)");
    }
    title.insert_str(0, &format!("{} [{label}]", mode.field_name(name)));
    title
}

pub(super) fn title_suffix(view: &CodeViewDiff) -> String {
    let mut title = String::new();
    if let Some(reason) = view.fallback {
        title.push_str(&format!(" (fallback: {reason})"));
    }
    if let Some(bps) = view.pcode_similarity_bps {
        title.push_str(&format!(" (p-code similarity {})", percent(bps)));
    }
    title
}

/// One field change as `- name: old` / `+ name: new` lines. A one-sided change prints only
/// the side that exists. In semantic mode a change whose two values are both empty is a
/// structural default with no information and is skipped (nested classes carry empty
/// `Inner.implements` / `Inner.protected namespace` defaults on both sides).
pub(super) fn field_lines(
    fields: &[FieldChange],
    mode: TextMode,
    digests: DigestStyle,
) -> Vec<(char, String)> {
    let mut lines = Vec::new();
    for field in fields {
        if mode.is_semantic() && field.old.is_empty() && field.new.is_empty() {
            continue;
        }
        let name = mode.field_name(&field.field);
        let old = mode.field(&field.field, &field.old, digests);
        let new = mode.field(&field.field, &field.new, digests);
        if field.old.is_empty() && !field.new.is_empty() {
            lines.push(('+', format!("{name}: {new}")));
        } else if !field.old.is_empty() && field.new.is_empty() {
            lines.push(('-', format!("{name}: {old}")));
        } else {
            lines.push(('-', format!("{name}: {old}")));
            lines.push(('+', format!("{name}: {new}")));
        }
    }
    lines
}

pub(super) fn empty_implements_line(text: &str) -> bool {
    let text = text.trim_end();
    text == "implements:" || text.ends_with(".implements:")
}

/// One rendered line before cleanup, with the mode that line itself uses: a synthetic
/// `metadata ...` header and a verbatim body stay raw even when the view is semantic.
fn effective_view_lines<'a>(
    hunk: &'a TextHunk,
    verbatim_body: bool,
    mode: TextMode,
) -> Vec<(char, &'a str, TextMode)> {
    // Header consumption is tracked per side: a changed signature renders as a delete and an
    // insert of the synthetic line, and each side has its own header slot. State 0 expects a
    // signature or metadata line, state 1 has seen the signature and may take metadata, and
    // state 2 is body for the rest of the view. A hunk that starts past line 1 has no header.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Header {
        Start,
        Signed,
        Body,
    }
    let is_synthetic_signature = |text: &str| {
        // A synthetic method signature is `signature [method ...] (params) -> type [flags]`.
        // Requiring the `(params) ->` shape keeps a body line that merely begins with the word
        // `signature` (a property named `signature`) out of the header.
        text.starts_with("signature ")
            && text.contains(" -> ")
            && text.find('(').is_some_and(|open| text.find(" -> ").is_some_and(|arrow| open < arrow))
    };
    let new_state = |state: Header, text: &str| -> (bool, Header) {
        match state {
            Header::Start if is_synthetic_signature(text) => (true, Header::Signed),
            Header::Start | Header::Signed if text.starts_with("metadata ") => (true, Header::Body),
            Header::Start | Header::Signed | Header::Body => (false, Header::Body),
        }
    };
    let start = if hunk.old_start <= 1 && hunk.new_start <= 1 {
        Header::Start
    } else {
        Header::Body
    };
    let mut old_header = start;
    let mut new_header = start;
    hunk.lines
        .iter()
        .map(|line| {
            let (prefix, text) = split_line(line);
            let header_line = match prefix {
                '-' => {
                    let (header, next) = new_state(old_header, text);
                    old_header = next;
                    header
                }
                '+' => {
                    let (header, next) = new_state(new_header, text);
                    new_header = next;
                    header
                }
                _ => {
                    let (old_header_line, old_next) = new_state(old_header, text);
                    let (new_header_line, new_next) = new_state(new_header, text);
                    old_header = old_next;
                    new_header = new_next;
                    old_header_line && new_header_line
                }
            };
            let line_mode = if text.starts_with("metadata ") || (verbatim_body && !header_line)
            {
                TextMode::Raw
            } else {
                mode
            };
            (prefix, text, line_mode)
        })
        .collect()
}

/// Semantic cleanup that keeps owner/namespace distinctions when two different raw lines in
/// one view would clean to the same text. Collision detection runs over the complete view —
/// every hunk and every context/delete/insert line — so a delete in one hunk cannot collapse
/// onto an insert in another hunk. A raw line repeated verbatim is not a collision by itself:
/// only distinct raw texts sharing a cleaned form are restored, which avoids turning every
/// duplicate into raw output or pairing candidates across lines.
#[derive(Clone, Debug, Default)]
pub(super) struct ViewCleanup {
    restored: BTreeSet<String>,
}

impl ViewCleanup {
    fn collapse(by_cleaned: BTreeMap<String, BTreeSet<String>>) -> Self {
        let mut restored = BTreeSet::new();
        for raws in by_cleaned.into_values() {
            if raws.len() > 1 {
                restored.extend(raws);
            }
        }
        Self { restored }
    }

    fn accumulate(
        by_cleaned: &mut BTreeMap<String, BTreeSet<String>>,
        hunk: &TextHunk,
        verbatim_body: bool,
        mode: TextMode,
    ) {
        if !mode.is_semantic() {
            return;
        }
        for (_, text, line_mode) in effective_view_lines(hunk, verbatim_body, mode) {
            if line_mode.is_semantic() {
                let cleaned = line_mode.line(text);
                by_cleaned
                    .entry(cleaned)
                    .or_default()
                    .insert(text.to_owned());
            }
        }
    }

    pub(super) fn for_view_hunks(
        hunks: &[TextHunk],
        verbatim_body: bool,
        mode: TextMode,
    ) -> Self {
        let mut by_cleaned = BTreeMap::new();
        for hunk in hunks {
            Self::accumulate(&mut by_cleaned, hunk, verbatim_body, mode);
        }
        Self::collapse(by_cleaned)
    }

    fn render(&self, text: &str, line_mode: TextMode) -> String {
        if line_mode.is_semantic() && self.restored.contains(text) {
            TextMode::Raw.line(text)
        } else {
            line_mode.line(text)
        }
    }
}

/// One view hunk's lines. A decompiled AS body and a raw p-code body are printed verbatim;
/// only the synthetic `signature ...` header lines those views prepend get semantic cleanup
/// (`metadata ...` carries user text and stays verbatim), and a `NormalizedPcode` body gets
/// semantic cleanup on non-metadata lines.
///
/// The synthetic header is a `signature ...` line optionally followed by a `metadata ...` line
/// at the start of the rendered view; once the body begins, a source line that happens to
/// start with `signature ` or `metadata ` must never re-enter the header.
#[allow(dead_code)]
pub(super) fn view_lines(
    hunk: &TextHunk,
    verbatim_body: bool,
    mode: TextMode,
) -> Vec<(char, String)> {
    let cleanup = ViewCleanup::for_view_hunks(std::slice::from_ref(hunk), verbatim_body, mode);
    view_lines_with(hunk, verbatim_body, mode, &cleanup)
}

pub(super) fn view_lines_with(
    hunk: &TextHunk,
    verbatim_body: bool,
    mode: TextMode,
    cleanup: &ViewCleanup,
) -> Vec<(char, String)> {
    effective_view_lines(hunk, verbatim_body, mode)
        .into_iter()
        .map(|(prefix, text, line_mode)| (prefix, cleanup.render(text, line_mode)))
        .collect()
}

fn whole_script_view_key(hunk: &TextHunk) -> String {
    if let Some(note) = hunk.header_note.as_deref() {
        if let Some(unit) = parse_unit_note(note) {
            return format!(
                "unit\u{1}{}\u{1}{}\u{1}{}",
                unit.name, unit.extension, unit.verbatim
            );
        }
    }
    String::from("structure")
}

/// Collision cleanup for the flattened hunks of an added/removed script, grouped per unit
/// view so hunks that belong to one view share one mapping while unrelated views do not.
pub(super) fn whole_script_cleanups(hunks: &[TextHunk], mode: TextMode) -> Vec<ViewCleanup> {
    let mut cleanups = vec![ViewCleanup::default(); hunks.len()];
    if !mode.is_semantic() {
        return cleanups;
    }
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, hunk) in hunks.iter().enumerate() {
        if trivial_initializer(hunk) {
            continue;
        }
        groups.entry(whole_script_view_key(hunk)).or_default().push(i);
    }
    for indices in groups.into_values() {
        let mut by_cleaned = BTreeMap::new();
        for &i in &indices {
            let hunk = &hunks[i];
            ViewCleanup::accumulate(
                &mut by_cleaned,
                hunk,
                is_verbatim_unit_hunk(hunk),
                mode,
            );
        }
        let cleanup = ViewCleanup::collapse(by_cleaned);
        for i in indices {
            cleanups[i] = cleanup.clone();
        }
    }
    cleanups
}

/// Prepared whole-script hunk body and whether semantic filtering removed any line (or the
/// whole trivial hunk). Callers use the flag to recompute virtual hunk starts.
pub(super) fn whole_script_hunk_lines_prepared(
    hunk: &TextHunk,
    mode: TextMode,
    cleanup: &ViewCleanup,
) -> (Option<Vec<(char, String)>>, bool) {
    if mode.is_semantic() && trivial_initializer(hunk) {
        return (None, true);
    }
    let verbatim = is_verbatim_unit_hunk(hunk);
    let mut lines = view_lines_with(hunk, verbatim, mode, cleanup);
    let mut filtered = false;
    if mode.is_semantic() && !verbatim {
        let before = lines.len();
        lines.retain(|(prefix, text)| !matches!(prefix, '-' | '+') || !empty_implements_line(text));
        filtered = lines.len() != before;
    }
    ((!lines.is_empty()).then_some(lines), filtered)
}

#[allow(dead_code)]
pub(super) fn whole_script_hunk_lines(
    hunk: &TextHunk,
    mode: TextMode,
) -> Option<Vec<(char, String)>> {
    let cleanups = whole_script_cleanups(std::slice::from_ref(hunk), mode);
    whole_script_hunk_lines_prepared(hunk, mode, &cleanups[0]).0
}

/// Both sides' line counts for lines that are actually printed; a context line counts on both
/// sides, exactly as the unified format defines it.
pub(super) fn line_counts(body: &[(char, String)]) -> (usize, usize) {
    let mut old_lines = 0;
    let mut new_lines = 0;
    for (prefix, _) in body {
        match prefix {
            '-' => old_lines += 1,
            '+' => new_lines += 1,
            _ => {
                old_lines += 1;
                new_lines += 1;
            }
        }
    }
    (old_lines, new_lines)
}

pub(super) fn trivial_initializer(hunk: &super::super::TextHunk) -> bool {
    let Some(note) = hunk.header_note.as_deref() else {
        return false;
    };
    let Some(unit) = parse_unit_note(note) else {
        return false;
    };
    let name = unit.name.as_str();
    // Top-level initializers carry the bare label; nested classes (and duplicate helpers)
    // prefix it with their displayed class key, e.g. `demo::Inner.class initializer`,
    // `Inner#2.instance initializer`, or `ProtectedNamespace(...)::Inner.class initializer`.
    // Match the exact trailing initializer suffix; this never matches a user method such as
    // `static initializer` or `reclass initializer`.
    let is_initializer = name == "class initializer"
        || name == "instance initializer"
        || name == "script initializer"
        || name
            .strip_suffix(".class initializer")
            .is_some_and(is_displayed_class_prefix)
        || name
            .strip_suffix(".instance initializer")
            .is_some_and(is_displayed_class_prefix);
    is_initializer
        && hunk.lines.len() == 1
        && {
            let (prefix, text) = split_line(&hunk.lines[0]);
            matches!(prefix, '-' | '+')
                && matches!(
                    text.trim(),
                    "signature () -> * [flags 00]" | "signature () -> *"
                )
        }
}

/// Whether `prefix` is a displayed class key from `build_pack`: a name, an optional `#N`
/// duplicate suffix, a `namespace::` qualifier (possibly a descriptor in parentheses), and
/// dot-separated nested class segments, each optionally scoped by `static `. It rejects
/// arbitrary prose so a user method whose name merely ends in `.class initializer` cannot be
/// mistaken for an initializer.
fn is_displayed_class_prefix(prefix: &str) -> bool {
    if prefix.is_empty() {
        return false;
    }
    split_top_level_segments(prefix).into_iter().all(|segment| {
        let local = segment.rsplit_once("::").map_or(segment, |(_, local)| local);
        let local = local.strip_prefix("static ").unwrap_or(local);
        let local = match local.rsplit_once('#') {
            Some((base, dup)) if !dup.is_empty() && dup.bytes().all(|b| b.is_ascii_digit()) => {
                base
            }
            _ => local,
        };
        !local.is_empty()
            && !local.chars().any(|c| {
                c.is_whitespace() || matches!(c, '[' | ']' | '(' | ')' | '.' | '#')
            })
    })
}

/// Split on dots that are outside parentheses and quoted strings, so namespace descriptors
/// such as `ProtectedNamespace("pkg:Cls")::Inner` stay in one segment.
fn split_top_level_segments(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => depth = depth.saturating_sub(1),
            b'.' if !quoted && depth == 0 => {
                out.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&text[start..]);
    out
}

/// Whether a flattened whole-script hunk carries a body that is printed verbatim: decompiled
/// AS source or a raw p-code listing. Only their synthetic header lines are cleaned.
pub(super) fn is_verbatim_unit_hunk(hunk: &super::super::TextHunk) -> bool {
    hunk.header_note
        .as_deref()
        .is_some_and(|note| parse_unit_note(note).is_some_and(|unit| unit.verbatim))
}

/// One flattened unit hunk note parsed back into its unit name, view title, file extension,
/// and whether its body is printed verbatim.
pub(super) struct UnitNote {
    pub(super) name: String,
    pub(super) title: String,
    pub(super) extension: &'static str,
    pub(super) verbatim: bool,
}

/// Parse the trailing view marker of a flattened unit hunk note. The note format produced by
/// `unit_hunks` is `<unit name> [<view label>][ (<fallback/extra>)...]`; a unit or method name
/// may itself contain a marker-shaped bracketed string, so only the last view marker followed
/// solely by parenthesized note suffixes is accepted.
pub(super) fn parse_unit_note(note: &str) -> Option<UnitNote> {
    const MARKERS: [(&str, &str, &str, bool); 3] = [
        (" [normalized p-code]", "normalized p-code", "pcode", false),
        (" [raw p-code]", "raw p-code", "pcode", true),
        (" [as]", "as", "as", true),
    ];
    let mut candidates: Vec<(usize, (&str, &str, &str, bool))> = MARKERS
        .iter()
        .filter_map(|marker| note.rfind(marker.0).map(|at| (at, *marker)))
        .collect();
    candidates.sort_by_key(|(at, marker)| (*at + marker.0.len(), marker.0.len()));
    let (at, (marker, label, extension, verbatim)) = candidates
        .into_iter()
        .rev()
        .find(|(at, marker)| is_note_suffixes(note[at + marker.0.len()..].trim()))?;
    let rest = note[at + marker.len()..].trim();
    let name = &note[..at];
    let mut title = format!("{name} [{label}]");
    if !rest.is_empty() {
        title.push(' ');
        title.push_str(rest);
    }
    Some(UnitNote {
        name: name.to_owned(),
        title,
        extension,
        verbatim,
    })
}

/// Note suffixes appended after the view marker by `unit_hunks`: each is a parenthesized
/// group (`(fallback: ...)`, an extra hunk note, `(non-semantic)`), optionally separated by
/// whitespace. Anything else means the marker belongs to the unit name, not to its view.
fn is_note_suffixes(mut rest: &str) -> bool {
    rest = rest.trim();
    while !rest.is_empty() {
        let Some(after_open) = rest.strip_prefix('(') else {
            return false;
        };
        let mut depth = 1usize;
        let mut close = None;
        for (i, ch) in after_open.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = close else {
            return false;
        };
        rest = after_open[close + 1..].trim_start();
    }
    true
}

pub(super) fn split_line(line: &DiffLine) -> (char, &str) {
    match line {
        DiffLine::Context(text) => (' ', text),
        DiffLine::Delete(text) => ('-', text),
        DiffLine::Insert(text) => ('+', text),
    }
}

pub(super) fn footer_tip_command(report: &DiffReport, opts: &RenderOptions) -> Option<String> {
    let target = hint_target(report)?;
    inspect_target_command(&target, opts)
}

/// The closing tip line shared by the readable and virtual-git projections. The command
/// quote syntax is POSIX shell escaping, so the line names its shell applicability first.
pub(super) fn footer_tip_line(cmd: &str) -> String {
    format!("# Tip: inspect bytecode with (POSIX sh / Git Bash): {cmd}")
}

pub(super) fn footer_tip(report: &DiffReport, opts: &RenderOptions) -> Option<String> {
    footer_tip_command(report, opts).map(|cmd| footer_tip_line(&cmd))
}

/// Whether a command component can be passed through [`plain`] and POSIX shell quoting
/// without changing which file/class/method it names. Control characters would be rewritten
/// into literal escapes that no longer match the real name (`\n`, `\u{1}`), so such a command
/// is rejected instead of emitted as a hint that cannot work.
fn command_part_lossless(part: &str) -> bool {
    // `plain` leaves tab alone (a POSIX single-quoted tab is lossless) and rewrites every
    // other control character, so only those rewritten controls make the command unreachable.
    !part.chars().any(|c| c.is_control() && c != '\t')
}

/// The inspect command for one target, or `None` when the caller supplied an empty or
/// control-character label (a path that cannot be represented in the command losslessly),
/// when a class or method carries control characters, or when the target names a side/class
/// pair whose label is unknown. An omitted label still uses its placeholder.
pub(super) fn inspect_target_command(
    target: &HintTarget<'_>,
    opts: &RenderOptions,
) -> Option<String> {
    fn label<'a>(side: Option<&'a str>, placeholder: &'a str) -> Option<&'a str> {
        match side {
            Some(label) if label.is_empty() || !command_part_lossless(label) => None,
            Some(label) => Some(label),
            None => Some(placeholder),
        }
    }
    if !command_part_lossless(target.method)
        || !command_part_lossless(target.old_class)
        || !command_part_lossless(target.new_class)
    {
        return None;
    }
    let command = |file: &str, class: &str| inspect_command(file, class, target.method);
    match target.sides {
        HintSides::Both => {
            let old = label(opts.old_label.as_deref(), DEFAULT_OLD_LABEL)?;
            let mut cmd = command(old, target.old_class);
            if let Some(new) = opts.new_label.as_deref() {
                if new.is_empty() || !command_part_lossless(new) {
                    return None;
                }
                if new != old {
                    cmd.push_str(&format!(" (new side: {})", command(new, target.new_class)));
                }
            } else if target.new_class != target.old_class {
                cmd.push_str(&format!(
                    " (new side: {})",
                    command(DEFAULT_NEW_LABEL, target.new_class)
                ));
            }
            Some(cmd)
        }
        HintSides::NewOnly => {
            let new = label(opts.new_label.as_deref(), DEFAULT_NEW_LABEL)?;
            Some(command(new, target.new_class))
        }
        HintSides::OldOnly => {
            let old = label(opts.old_label.as_deref(), DEFAULT_OLD_LABEL)?;
            Some(command(old, target.old_class))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HintSides {
    Both,
    NewOnly,
    OldOnly,
}

pub(super) struct HintTarget<'a> {
    pub(super) old_class: &'a str,
    pub(super) new_class: &'a str,
    pub(super) method: &'a str,
    pub(super) sides: HintSides,
}

fn hint_target(report: &DiffReport) -> Option<HintTarget<'_>> {
    let mut best: Option<(u8, HintTarget<'_>)> = None;
    for script in &report.scripts {
        if script.language != ScriptLanguage::As3 {
            continue;
        }
        let (old_key, new_key, units) = match &script.change {
            ScriptChange::Modified { units, .. } => {
                (script.key.as_str(), script.key.as_str(), units)
            }
            ScriptChange::Renamed {
                old_key,
                new_key,
                units,
                ..
            } => (old_key.as_str(), new_key.as_str(), units),
            ScriptChange::Added { .. } | ScriptChange::Removed { .. } => continue,
        };
        for unit in units {
            let Some(method) = unique_hint_method(unit, units) else {
                continue;
            };
            let candidate = match unit.verdict {
                SemanticVerdict::Changed { .. } | SemanticVerdict::NonSemantic => {
                    let rank = u8::from(matches!(unit.verdict, SemanticVerdict::NonSemantic));
                    Some((
                        rank,
                        unit_class(old_key, &unit.name)
                            .zip(unit_class(new_key, &unit.name))
                            .map(|(old_class, new_class)| HintTarget {
                                old_class,
                                new_class,
                                method,
                                sides: HintSides::Both,
                            }),
                    ))
                }
                SemanticVerdict::Added => Some((
                    2,
                    unit_class(new_key, &unit.name).map(|new_class| HintTarget {
                        old_class: "",
                        new_class,
                        method,
                        sides: HintSides::NewOnly,
                    }),
                )),
                SemanticVerdict::Removed => Some((
                    3,
                    unit_class(old_key, &unit.name).map(|old_class| HintTarget {
                        old_class,
                        new_class: "",
                        method,
                        sides: HintSides::OldOnly,
                    }),
                )),
            };
            let Some((rank, Some(target))) = candidate else {
                continue;
            };
            if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
                best = Some((rank, target));
            }
        }
    }
    best.map(|(_, target)| target)
}

pub(super) fn inspect_command(file: &str, class: &str, method: &str) -> String {
    let file = plain(file);
    let class = plain(class);
    let method = plain(method);
    let method_flag = if method.starts_with('-') {
        format!("--method={}", shell_arg(&method))
    } else {
        format!("--method {}", shell_arg(&method))
    };
    if file.starts_with('-') || class.starts_with('-') {
        format!(
            "lumen-swf-cli pcode {method_flag} -- {} {}",
            shell_arg(&file),
            shell_arg(&class),
        )
    } else {
        format!(
            "lumen-swf-cli pcode {} {} {method_flag}",
            shell_arg(&file),
            shell_arg(&class),
        )
    }
}

fn shell_arg(arg: &str) -> String {
    let plain_arg = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '/'));
    if plain_arg {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// The script key without the virtual ` [tag]` / ` #N` disambiguation suffixes the report
/// adds for colliding ABCs or duplicate definitions. The CLI resolves scripts by the plain
/// `Entry::full_name()`, so a hint must name that source form.
pub(super) fn hint_script_name(key: &str) -> &str {
    let key = key
        .rsplit_once(" #")
        .filter(|(_, dup)| !dup.is_empty() && dup.bytes().all(|b| b.is_ascii_digit()))
        .map_or(key, |(base, _)| base);
    if key.ends_with(']') {
        if let Some(at) = key.find(" [") {
            return &key[..at];
        }
    }
    key
}

/// The method label the `pcode --method` CLI accepts for a rendered unit, or `None` when no
/// CLI target can be proven to exist. The unit display puts a nested class prefix in front of
/// the trait name (`Inner.class initializer`), while `lumen::abc::scripts::methods` labels the
/// entry by the unqualified local method (`Inner.class initializer`). A `::` namespace
/// qualifier only appears when another local method shares the CLI label, so the CLI ordinal
/// cannot be recovered and no hint is emitted.
pub(super) fn hint_method(label: &str) -> Option<&str> {
    if label.contains(" (")
        || label.ends_with(')')
        || label.is_empty()
        // A namespace-qualified display exists precisely because another method in the same
        // script shares this local name. The CLI only addresses methods by `local`/`local (N)`,
        // and the ordinal is not recoverable from the report, so no safe command exists.
        || label.contains("::")
        || label.contains('#')
    {
        return None;
    }
    // `methods()` exposes one nested class level at a time (`Inner.go`,
    // `Inner.static go`, `Inner.class initializer`); a deeper dotted prefix is not an
    // addressable CLI label. A dot inside the method name itself is not a valid AS3
    // identifier, so every dot belongs to that nested class prefix.
    let nested_prefix = label.rsplit_once('.').map(|(prefix, _)| prefix);
    if let Some(prefix) = nested_prefix {
        if prefix.contains('.') {
            return None;
        }
    }
    Some(label)
}

/// The CLI method label for a unit when no sibling unit in the same script maps to the same
/// label. Namespace-qualified methods sharing a local name would otherwise all point at one
/// ambiguous `--method <local>` (the CLI disambiguates duplicates with ` (2)` labels whose
/// assignment is not recoverable from the report), so an ambiguous unit gets no hint.
pub(super) fn unique_hint_method<'a>(
    unit: &'a super::super::UnitDiff,
    units: &[super::super::UnitDiff],
) -> Option<&'a str> {
    let method = hint_method(&unit.name)?;
    let same = units
        .iter()
        .filter(|other| normalized_hint_method(&other.name) == Some(method))
        .count();
    (same == 1).then_some(method)
}

/// The CLI label a unit would share with a duplicate display suffix (`run #2` still competes
/// for the CLI's base `run` label), used only to detect ambiguous hint targets.
fn normalized_hint_method(label: &str) -> Option<&str> {
    let label = label
        .rsplit_once(" #")
        .filter(|(_, dup)| !dup.is_empty() && dup.bytes().all(|b| b.is_ascii_digit()))
        .map_or(label, |(base, _)| base);
    hint_method(label)
}

/// The script name and CLI method label for a rendered unit, when the pair addresses an
/// existing `pcode <file> <script> --method <label>` target.
pub(super) fn hint_class<'a>(key: &'a str, label: &str) -> Option<&'a str> {
    hint_method(label)?;
    let key = hint_script_name(key);
    if key.is_empty() || key.starts_with('<') {
        return None;
    }
    Some(key)
}

pub(super) fn unit_class<'a>(key: &'a str, label: &'a str) -> Option<&'a str> {
    hint_class(key, label)
}

#[cfg(test)]
mod tests;
