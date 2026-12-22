//! Diffing of the SWF-level control and metadata tags: file attributes, script limits,
//! metadata, background color, protection, product info, imports, and scene/frame labels.
//!
//! The tags are independent records, so a repeated tag of the same code is distinguished by
//! a `base #N` prefix and an unparsable body becomes a `<truncated:hex>` placeholder instead
//! of silently disappearing. The byte layouts come from [`crate::diff::tag_meta`]; only the
//! presentation (snake_case keys, value rendering) lives here.

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::diff::tag_meta::meta;
use crate::io::Reader;
use crate::tags::{code, Tag};
use crate::Swf;

use super::super::{DiffOptions, DiffReport, FieldChange};
use super::super::util::{diff_field_maps, hash_hex, hex_bytes};
pub(super) fn diff(old: &Swf, new: &Swf, opts: &DiffOptions, report: &mut DiffReport) {
    // A class/asset filter narrows the run to the matching keys; the global SWF metadata
    // (`dc:date`, `compile_date`) would only add noise to that report. An explicit
    // `--kinds swf` still compares it.
    if opts.filter.is_some() && opts.kinds.is_empty() {
        return;
    }
    let old = collect_swf_meta_fields(old, opts.show_non_semantic);
    let new = collect_swf_meta_fields(new, opts.show_non_semantic);
    for change in diff_field_maps(&old, &new) {
        match expand_rdf_metadata(&change) {
            Some(leaves) if !leaves.is_empty() => {
                report.summary.modified += leaves.len();
                report.swf.extend(leaves);
            }
            Some(_) if !opts.show_non_semantic => report.summary.non_semantic_suppressed += 1,
            _ => {
                report.summary.modified += 1;
                report.swf.push(change);
            }
        }
    }
}

/// Expand each changed RDF tag independently. `None` preserves the raw field, while an
/// empty expansion means only the spelling of the same decoded leaf text changed.
fn expand_rdf_metadata(change: &FieldChange) -> Option<Vec<FieldChange>> {
    let key = &change.field;
    if !(key == "metadata" || key.starts_with("metadata #"))
        || !change.old.contains("<rdf:RDF")
        || !change.new.contains("<rdf:RDF")
    {
        return None;
    }
    let old = RdfDocument::parse(&change.old)?;
    let new = RdfDocument::parse(&change.new)?;
    if old.markup != new.markup {
        return None;
    }
    let leaves: Vec<FieldChange> = old
        .leaves
        .iter()
        .filter_map(|(label, old_text)| {
            let new_text = new.leaves.get(label)?;
            (old_text != new_text).then(|| FieldChange {
                field: format!("{key}.{label}"),
                old: old_text.clone(),
                new: new_text.clone(),
            })
        })
        .collect();
    Some(leaves)
}

/// One side's RDF metadata reduced to what a diff can address: the text of every leaf element
/// keyed by its label, and the element tree both sides must share for the comparison to mean
/// anything.
struct RdfDocument<'a> {
    // Exact XML between leaf values, including indentation and processing instructions.
    markup: Vec<&'a str>,
    leaves: BTreeMap<String, String>,
}

/// One element still open while parsing.
struct RdfElement {
    name: String,
    path: String,
    text: String,
    children: usize,
    content_start: usize,
}

impl<'a> RdfDocument<'a> {
    /// Parses the XML a metadata tag holds: elements, attributes, text, comments, and the XML
    /// declaration.
    ///
    /// `None` for anything the leaf comparison cannot describe faithfully — unbalanced or
    /// misnested tags, several roots, text outside the root, text mixed into an element that
    /// also has children. The caller then keeps the raw field, so nothing is hidden.
    fn parse(xml: &'a str) -> Option<Self> {
        let mut markup = Vec::new();
        let mut cursor = 0;
        let mut open: Vec<RdfElement> = Vec::new();
        let mut leaves: Vec<(String, String, String)> = Vec::new();
        let mut roots = 0usize;
        let mut rest = xml;
        loop {
            let next = match rest.find('<') {
                Some(at) => {
                    push_escaped_text(&mut open, &rest[..at])?;
                    &rest[at..]
                }
                None => {
                    push_escaped_text(&mut open, rest)?;
                    break;
                }
            };
            if let Some(after) = next.strip_prefix("</") {
                let name = element_name(after[..after.find('>')?].trim())?;
                let element = open.pop()?;
                if element.name != name {
                    return None;
                }
                if element.children == 0 {
                    let end = xml.len() - next.len();
                    markup.push(&xml[cursor..element.content_start]);
                    cursor = end;
                    leaves.push((element.path, element.name, element.text));
                } else if !element.text.trim().is_empty() {
                    return None;
                }
                rest = &after[after.find('>')? + 1..];
            } else if let Some(after) = next.strip_prefix("<!--") {
                if !open.is_empty() {
                    return None;
                }
                rest = &after[after.find("-->")? + 3..];
            } else if let Some(after) = next.strip_prefix("<?") {
                if !open.is_empty() {
                    return None;
                }
                rest = &after[after.find("?>")? + 2..];
            } else if let Some(after) = next.strip_prefix("<![CDATA[") {
                let end = after.find("]]>")?;
                push_cdata_text(&mut open, &after[..end])?;
                rest = &after[end + 3..];
            } else if next.starts_with("<!") {
                return None;
            } else {
                let body = &next[1..];
                let end = tag_end(body)?;
                let tag = body[..end].trim();
                let self_closing = tag.ends_with('/');
                let name = tag.strip_suffix('/').unwrap_or(tag).split_whitespace().next()?;
                let name = element_name(name)?;
                if open.is_empty() {
                    roots += 1;
                    if roots > 1 {
                        return None;
                    }
                }
                let path = open.last().map_or_else(|| name.clone(), |parent| format!("{}/{}", parent.path, name));
                if let Some(parent) = open.last_mut() {
                    parent.children += 1;
                }
                if self_closing {
                    leaves.push((path, name, String::new()));
                } else {
                    open.push(RdfElement {
                        name,
                        path,
                        text: String::new(),
                        children: 0,
                        content_start: xml.len() - body.len() + end + 1,
                    });
                }
                rest = &body[end + 1..];
            }
        }
        if !open.is_empty() || roots != 1 {
            return None;
        }
        // A leaf name that repeats needs its path to stay addressable; a unique one is short
        // enough to be the field name on its own.
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for (_, name, _) in &leaves {
            *counts.entry(name.clone()).or_insert(0) += 1;
        }
        let labels: Vec<String> = leaves
            .iter()
            .map(|(path, name, _)| {
                if counts.get(name) == Some(&1) { name.clone() } else { path.clone() }
            })
            .collect();
        // Several leaves can still share one label: every item of an `rdf:Bag` has the same
        // path. Number those in document order, so one item's text cannot overwrite another's
        // in the `BTreeMap` (which keeps only the last value for a duplicate key).
        let mut label_counts: BTreeMap<String, usize> = BTreeMap::new();
        for label in &labels {
            *label_counts.entry(label.clone()).or_insert(0) += 1;
        }
        let mut ordinals: BTreeMap<String, usize> = BTreeMap::new();
        let leaves = leaves
            .into_iter()
            .zip(labels)
            .map(|((_, _, text), label)| {
                let label = if label_counts.get(&label) == Some(&1) {
                    label
                } else {
                    let ordinal = ordinals.entry(label.clone()).or_insert(0);
                    *ordinal += 1;
                    format!("{label}#{ordinal}")
                };
                (label, text)
            })
            .collect();
        markup.push(&xml[cursor..]);
        Some(Self { leaves, markup })
    }
}

/// Appends element text, refusing non-blank text outside any element.
fn push_text(open: &mut [RdfElement], text: &str) -> Option<()> {
    match open.last_mut() {
        Some(element) => {
            element.text.push_str(text);
            Some(())
        }
        None if text.trim().is_empty() => Some(()),
        None => None,
    }
}

/// Appends ordinary element text after decoding the XML entity references it holds.
///
/// `None` when an entity cannot be decoded; the whole document then keeps its raw field.
fn push_escaped_text(open: &mut [RdfElement], text: &str) -> Option<()> {
    let decoded = unescape_xml_text(text)?;
    push_text(open, &decoded)
}

/// Appends CDATA content verbatim: a CDATA section is literal text, so `&amp;` inside it stays
/// `&amp;` while the same spelling in ordinary text means `&`.
fn push_cdata_text(open: &mut [RdfElement], text: &str) -> Option<()> {
    open.last_mut()?.text.push_str(text);
    Some(())
}

/// Decodes the XML entity references in `text`, borrowing the input when it holds none.
///
/// Only the five predefined entities and numeric character references are decoded. Anything
/// else — an unknown entity name, an unterminated `&`, a numeric value outside the XML 1.0
/// character range — returns `None`, so the caller keeps the raw metadata instead of guessing.
fn unescape_xml_text(text: &str) -> Option<Cow<'_, str>> {
    if !text.contains('&') {
        return Some(Cow::Borrowed(text));
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let semicolon = after.find(';')?;
        let entity = &after[..semicolon];
        rest = &after[semicolon + 1..];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let body = entity.strip_prefix('#')?;
                let (digits, radix) = body.strip_prefix('x').map_or((body, 10), |hex| (hex, 16));
                if digits.starts_with('+') {
                    return None;
                }
                let code = u32::from_str_radix(digits, radix).ok()?;
                if !is_xml_char(code) {
                    return None;
                }
                out.push(char::from_u32(code)?);
            }
        }
    }
    out.push_str(rest);
    Some(Cow::Owned(out))
}

/// Whether `code` is a character XML 1.0 allows, `0` and the surrogate range excluded.
fn is_xml_char(code: u32) -> bool {
    matches!(code, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

/// The element name a field label uses: the qualified name with at most one namespace prefix,
/// so `dc:date` stays `dc:date` while a doubly qualified name collapses to its last two
/// segments. `None` for anything that is not a bare name.
fn element_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    let segments: Vec<&str> = name.split(':').collect();
    let keep = segments.len().min(2);
    Some(segments[segments.len() - keep..].join(":"))
}

/// The index of the `>` closing a tag, skipping angle brackets inside quoted attribute values.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (at, c) in text.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(open), c) if c == open => quote = None,
            (None, '>') => return Some(at),
            _ => {}
        }
    }
    None
}

/// One side's SWF metadata control tags, flattened into string fields.
struct TagFields {
    fields: BTreeMap<String, String>,
    counts: BTreeMap<String, usize>,
}

impl TagFields {
    fn new() -> Self {
        Self { fields: BTreeMap::new(), counts: BTreeMap::new() }
    }

    fn next_prefix(&mut self, base: &str) -> String {
        let seen = self.counts.entry(base.to_string()).or_insert(0);
        *seen += 1;
        if *seen == 1 { base.to_string() } else { format!("{base} #{seen}") }
    }

    fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.fields.insert(key.into(), value.into());
    }

    fn set_truncated(&mut self, key: impl Into<String>, body: &[u8]) {
        self.set(key, format!("<truncated:{}>", hex_bytes(body)));
    }
}

struct CheckedStr {
    decoded: String,
    raw_hash: Option<String>,
    terminated: bool,
}

impl CheckedStr {
    /// Debug-escaped rendering used for list items, where a raw name could otherwise imitate
    /// a delimiter. Malformed UTF-8 and missing NULs stay marked by hash/suffix so they cannot
    /// collapse onto a valid string.
    fn escaped_symbol(&self) -> String {
        let mut s = format!("{:?}", self.decoded);
        if let Some(hash) = &self.raw_hash {
            s.push_str(&format!(" [raw:{hash}]"));
        }
        if !self.terminated {
            s.push_str(" [unterminated]");
        }
        s
    }
}

/// Reads a NUL-terminated SWF string while recording UTF-8 validity and NUL termination, so
/// distinct invalid UTF-8 byte sequences or unterminated payloads never silently collapse.
fn read_checked_cstr(r: &mut Reader) -> crate::Result<CheckedStr> {
    let mut raw = Vec::new();
    let mut terminated = false;
    while !r.is_empty() {
        let b = r.u8()?;
        if b == 0 {
            terminated = true;
            break;
        }
        raw.push(b);
    }
    let (decoded, raw_hash) = match std::str::from_utf8(&raw) {
        Ok(s) => (s.to_owned(), None),
        Err(_) => (String::from_utf8_lossy(&raw).into_owned(), Some(hash_hex(&raw))),
    };
    Ok(CheckedStr { decoded, raw_hash, terminated })
}

fn format_trailing(trailing: &[u8]) -> String {
    format!("{} bytes (blake3 {})", trailing.len(), hash_hex(trailing))
}

fn collect_swf_meta_fields(swf: &Swf, show_non_semantic: bool) -> BTreeMap<String, String> {
    let mut out = TagFields::new();
    for tag in &swf.timeline.tags {
        let mut r = Reader::new(&tag.body);
        match tag.code {
            code::FILE_ATTRIBUTES => parse_file_attributes(&mut out, &mut r, tag),
            code::SCRIPT_LIMITS => parse_script_limits(&mut out, &mut r, tag),
            code::METADATA => parse_metadata(&mut out, &mut r),
            code::SET_BACKGROUND_COLOR => parse_background_color(&mut out, &mut r, tag),
            code::PROTECT => parse_protect(&mut out, &mut r),
            code::ENABLE_DEBUGGER => parse_enable_debugger(&mut out, &mut r),
            code::ENABLE_DEBUGGER2 => parse_enable_debugger2(&mut out, &mut r, tag),
            code::ENABLE_TELEMETRY => parse_enable_telemetry(&mut out, &mut r, tag),
            code::PRODUCT_INFO => parse_product_info(&mut out, &mut r, tag),
            code::DEBUG_ID => parse_debug_id(&mut out, tag),
            code::IMPORT_ASSETS | code::IMPORT_ASSETS2 => {
                parse_import_assets(&mut out, &mut r, tag, show_non_semantic)
            }
            code::DEFINE_SCENE_AND_FRAME_LABEL_DATA => parse_scene_and_frame_labels(&mut out, &mut r, tag),
            _ if super::super::tag_meta::is_uncovered_tag(tag.code) => {
                let prefix = out.next_prefix(&format!("unknown_tag.{}", tag.code));
                out.set(prefix, format_trailing(&tag.body));
            }
            _ => {}
        }
    }
    out.fields
}

fn parse_file_attributes(out: &mut TagFields, r: &mut Reader, tag: &Tag) {
    let prefix = out.next_prefix("file_attributes");
    let Ok(flags) = meta::file_attributes(r) else {
        out.set_truncated(prefix, &tag.body);
        return;
    };
    out.set(format!("{prefix}.use_direct_blit"), (flags & 0x40 != 0).to_string());
    out.set(format!("{prefix}.use_gpu"), (flags & 0x20 != 0).to_string());
    out.set(format!("{prefix}.has_metadata"), (flags & 0x10 != 0).to_string());
    out.set(format!("{prefix}.actionscript3"), (flags & 0x08 != 0).to_string());
    out.set(format!("{prefix}.no_cross_domain_cache"), (flags & 0x04 != 0).to_string());
    out.set(format!("{prefix}.use_network"), (flags & 0x01 != 0).to_string());
    if flags & 0x02 != 0 {
        out.set(format!("{prefix}.swf_relative_urls"), "true");
    }
    let extra = flags & !0x7f;
    if extra != 0 {
        out.set(format!("{prefix}.extra_flags"), format!("0x{extra:08x}"));
    }
}

fn parse_script_limits(out: &mut TagFields, r: &mut Reader, tag: &Tag) {
    let prefix = out.next_prefix("script_limits");
    match meta::script_limits(r) {
        Ok((max_recursion_depth, script_timeout_seconds)) => {
            out.set(format!("{prefix}.max_recursion_depth"), max_recursion_depth.to_string());
            out.set(format!("{prefix}.script_timeout_seconds"), script_timeout_seconds.to_string());
        }
        Err(_) => out.set_truncated(prefix, &tag.body),
    }
}

/// RDF metadata is compared with CRLF folded to LF: the line ending is a writer artifact, not
/// document content. Invalid UTF-8, missing NUL termination, or trailing bytes after NUL are
/// surfaced explicitly via companion fields so malformed payloads cannot silently collide.
fn parse_metadata(out: &mut TagFields, r: &mut Reader) {
    let key = out.next_prefix("metadata");
    if let Ok(s) = read_checked_cstr(r) {
        let xml = s.decoded.replace("\r\n", "\n");
        out.set(key.clone(), xml);
        if let Some(hash) = s.raw_hash {
            out.set(format!("{key}.raw_hash"), hash);
        }
        if !s.terminated {
            out.set(format!("{key}.unterminated"), "true");
        }
        let trailing = r.rest();
        if !trailing.is_empty() {
            out.set(format!("{key}.trailing_bytes"), format_trailing(trailing));
        }
    } else {
        out.set(key, String::new());
    }
}

fn parse_background_color(out: &mut TagFields, r: &mut Reader, tag: &Tag) {
    let key = out.next_prefix("background_color");
    match meta::background_color(r) {
        Ok(color) => out.set(key, color.hex()),
        Err(_) => out.set_truncated(key, &tag.body),
    }
}

/// Shared rendering of `PROTECT` / `ENABLE_DEBUGGER` / `ENABLE_DEBUGGER2`: a tag without a
/// hash stays a plain status word, one with a hash reports it in parentheses.
fn protected_value(hash: Option<String>, present: &str) -> String {
    match hash {
        None => present.to_string(),
        Some(hash) if hash.is_empty() => present.to_string(),
        Some(hash) => format!("{present} ({hash})"),
    }
}

fn record_optional_hash_string(
    out: &mut TagFields,
    key: String,
    r: &mut Reader,
    present: &str,
) {
    if r.is_empty() {
        out.set(key, present.to_string());
        return;
    }
    match read_checked_cstr(r) {
        Ok(s) => {
            let value = protected_value(Some(s.decoded), present);
            out.set(key.clone(), value);
            if let Some(hash) = s.raw_hash {
                out.set(format!("{key}.raw_hash"), hash);
            }
            if !s.terminated {
                out.set(format!("{key}.unterminated"), "true");
            }
            let trailing = r.rest();
            if !trailing.is_empty() {
                out.set(format!("{key}.trailing_bytes"), format_trailing(trailing));
            }
        }
        Err(_) => out.set(key, present.to_string()),
    }
}

fn parse_protect(out: &mut TagFields, r: &mut Reader) {
    let key = out.next_prefix("protect");
    record_optional_hash_string(out, key, r, "present");
}

fn parse_enable_debugger(out: &mut TagFields, r: &mut Reader) {
    let key = out.next_prefix("enable_debugger");
    record_optional_hash_string(out, key, r, "enabled");
}

fn parse_enable_debugger2(out: &mut TagFields, r: &mut Reader, tag: &Tag) {
    let key = out.next_prefix("enable_debugger2");
    if r.skip(2).is_err() {
        out.set(key, format!("<truncated:{}>", hex_bytes(&tag.body)));
        return;
    }
    record_optional_hash_string(out, key, r, "enabled");
}

/// Telemetry carries an optional 32-byte digest after a two-byte header; a shorter tail is
/// reported as truncated rather than as a shortened digest.
fn parse_enable_telemetry(out: &mut TagFields, r: &mut Reader, tag: &Tag) {
    let key = out.next_prefix("enable_telemetry");
    let value = match meta::telemetry_digest(r) {
        Ok(Some(digest)) => format!("protected ({digest})"),
        Ok(None) => "enabled".to_string(),
        Err(_) => format!("<truncated:{}>", hex_bytes(&tag.body)),
    };
    out.set(key, value);
}

fn parse_product_info(out: &mut TagFields, r: &mut Reader, tag: &Tag) {
    let prefix = out.next_prefix("product_info");
    match meta::product_info(r) {
        Ok((product_id, edition, major, minor, build, date)) => {
            out.set(format!("{prefix}.product_id"), product_id.to_string());
            out.set(format!("{prefix}.edition"), edition.to_string());
            out.set(format!("{prefix}.version"), format!("{major}.{minor}"));
            out.set(format!("{prefix}.build"), build.to_string());
            out.set(format!("{prefix}.compile_date"), compile_date(date));
        }
        Err(_) => out.set_truncated(prefix, &tag.body),
    }
}

/// The largest epoch-millisecond compile stamp rendered as a date: 2100-01-01T00:00:00Z.
/// Anything later keeps the bare number rather than inventing a date for it.
const COMPILE_DATE_MAX_MS: u64 = 4_102_444_800_000;

/// `ms (iso_utc)` for a plausible epoch-millisecond compile stamp, or the bare number when it
/// is outside [`COMPILE_DATE_MAX_MS`]. The stamp is written in UTC by the compiler, which is
/// exactly what the trailing `Z` claims.
pub(super) fn compile_date(ms: u64) -> String {
    if ms > COMPILE_DATE_MAX_MS {
        return ms.to_string();
    }
    let seconds = (ms / 1000) as i64;
    let (year, month, day) = civil_from_days(seconds / 86_400);
    let second_of_day = seconds % 86_400;
    format!(
        "{ms} ({year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z)",
        second_of_day / 3600,
        (second_of_day / 60) % 60,
        second_of_day % 60
    )
}

/// `(year, month, day)` of a day count since 1970-01-01, by Howard Hinnant's `civil_from_days`.
///
/// Pure integer arithmetic: the era shift keeps every intermediate non-negative, so the 400-year
/// leap rule is evaluated exactly without a calendar crate.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 { shifted } else { shifted - 146_096 } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // March is month 0 in this formulation; `month_index` 0..=11 comes back out as 3..=12, 1..=2.
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

fn parse_debug_id(out: &mut TagFields, tag: &Tag) {
    let key = out.next_prefix("debug_id");
    out.set(key, meta::debug_id(&tag.body));
}

/// Imported symbol names are encoded per entry and sorted so an edited import list diffs
/// cleanly without delimiter collisions (`["A", "B"]` vs `["A, B"]`). Expanded mode also
/// preserves the raw character IDs assigned to each imported symbol.
fn parse_import_assets(
    out: &mut TagFields,
    r: &mut Reader,
    tag: &Tag,
    show_non_semantic: bool,
) {
    let prefix = out.next_prefix("import_assets");
    let parsed = (|| -> crate::Result<(
        CheckedStr,
        Option<[u8; 20]>,
        Vec<(u16, CheckedStr)>,
        Option<u8>,
        Option<u8>,
    )> {
        let url = read_checked_cstr(r)?;
        let mut digest = None;
        let mut download_now = None;
        let mut has_digest = None;
        if tag.code == code::IMPORT_ASSETS2 {
            let download = r.u8()?;
            let has = r.u8()?;
            if has > 1 {
                // Only 0/1 are defined; anything else cannot be parsed as an optional digest
                // without silently treating an unknown flag as "no digest".
                return Err(crate::Error::Other(format!("invalid ImportAssets2 hasDigest {has}")));
            }
            download_now = Some(download);
            has_digest = Some(has);
            if has == 1 {
                let bytes = r.bytes(20)?;
                let mut sha1 = [0u8; 20];
                sha1.copy_from_slice(bytes);
                digest = Some(sha1);
            }
        }
        let count = r.u16()?;
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let id = r.u16()?;
            let name = read_checked_cstr(r)?;
            entries.push((id, name));
        }
        Ok((url, digest, entries, download_now, has_digest))
    })();
    match parsed {
        Ok((url, digest, entries, download_now, has_digest)) => {
            out.set(
                format!("{prefix}.tag_kind"),
                if tag.code == code::IMPORT_ASSETS2 {
                    "ImportAssets2"
                } else {
                    "ImportAssets"
                },
            );
            if let Some(download_now) = download_now {
                out.set(format!("{prefix}.download_now"), download_now.to_string());
            }
            if let Some(has_digest) = has_digest {
                out.set(format!("{prefix}.has_digest"), has_digest.to_string());
            }
            out.set(format!("{prefix}.url"), url.decoded);
            if let Some(hash) = url.raw_hash {
                out.set(format!("{prefix}.url_raw_hash"), hash);
            }
            if !url.terminated {
                out.set(format!("{prefix}.url_unterminated"), "true");
            }
            if let Some(sha1) = digest {
                out.set(format!("{prefix}.sha1"), meta::hex(&sha1));
            }
            let rendered = if show_non_semantic {
                let mut pairs: Vec<(String, u16)> = entries
                    .iter()
                    .map(|(id, name)| (name.escaped_symbol(), *id))
                    .collect();
                pairs.sort();
                pairs
                    .into_iter()
                    .map(|(sym, id)| format!("id:{id} => {sym}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                let mut symbols: Vec<String> = entries
                    .iter()
                    .map(|(_, name)| name.escaped_symbol())
                    .collect();
                symbols.sort();
                symbols.join(", ")
            };
            out.set(format!("{prefix}.symbols"), rendered);
            let trailing = r.rest();
            if !trailing.is_empty() {
                out.set(format!("{prefix}.trailing_bytes"), format_trailing(trailing));
            }
        }
        Err(_) => out.set_truncated(prefix, &tag.body),
    }
}

/// Scene and frame labels are one-based for display; the tag stores zero-based offsets.
fn parse_scene_and_frame_labels(out: &mut TagFields, r: &mut Reader, tag: &Tag) {
    let prefix = out.next_prefix("scene_frame_labels");
    let parsed = (|| -> crate::Result<(Vec<(u32, CheckedStr)>, Vec<(u32, CheckedStr)>)> {
        let scene_count = r.encoded_u32()?;
        let mut scenes = Vec::new();
        for _ in 0..scene_count {
            let offset = r.encoded_u32()?;
            let name = read_checked_cstr(r)?;
            scenes.push((offset, name));
        }
        let label_count = r.encoded_u32()?;
        let mut labels = Vec::new();
        for _ in 0..label_count {
            let frame = r.encoded_u32()?;
            let name = read_checked_cstr(r)?;
            labels.push((frame, name));
        }
        Ok((scenes, labels))
    })();
    match parsed {
        Ok((scenes, labels)) => {
            if !scenes.is_empty() {
                let names: Vec<String> = scenes
                    .into_iter()
                    .map(|(offset, name)| {
                        format!("frame {}: {}", u64::from(offset) + 1, name.escaped_symbol())
                    })
                    .collect();
                out.set(format!("{prefix}.scenes"), names.join("; "));
            }
            if !labels.is_empty() {
                let names: Vec<String> = labels
                    .into_iter()
                    .map(|(frame, name)| {
                        format!("frame {}: {}", u64::from(frame) + 1, name.escaped_symbol())
                    })
                    .collect();
                out.set(format!("{prefix}.frame_labels"), names.join("; "));
            }
            let trailing = r.rest();
            if !trailing.is_empty() {
                out.set(format!("{prefix}.trailing_bytes"), format_trailing(trailing));
            }
        }
        Err(_) => out.set_truncated(prefix, &tag.body),
    }
}

#[cfg(test)]
mod tests {
    use super::compile_date;
    use crate::diff::{diff_swfs, AssetChange, DiffKind, DiffOptions, DiffReport};
    use crate::export::Kind;
    use crate::tags::{code, Tag};
    use crate::types::Rect;
    use crate::{Compression, SaveOptions, Swf};

    fn make_swf(tags: Vec<Tag>) -> Swf {
        make_swf_at(24.0, tags)
    }

    fn make_swf_at(rate: f32, tags: Vec<Tag>) -> Swf {
        let mut all = tags;
        all.push(Tag::new(code::SHOW_FRAME, vec![]));
        all.push(Tag::new(code::END, vec![]));
        let swf = Swf::new(
            10,
            Rect {
                x_min: 0,
                x_max: 16000,
                y_min: 0,
                y_max: 12000,
            },
            rate,
            1,
            all,
        );
        let bytes = swf
            .save(&SaveOptions {
                compression: Compression::None,
                encrypt: false,
            })
            .unwrap();
        Swf::parse(&bytes).unwrap()
    }

    fn rdf_metadata(date: &str) -> Vec<u8> {
        format!("<rdf:RDF><rdf:Description><dc:date>{date}</dc:date></rdf:Description></rdf:RDF>\0")
            .into_bytes()
    }

    fn rdf_bag(date: &str, first: &str) -> Vec<u8> {
        format!(
            "<rdf:RDF><rdf:Description><dc:date>{date}</dc:date><rdf:Bag><rdf:li>{first}</rdf:li><rdf:li>B</rdf:li></rdf:Bag></rdf:Description></rdf:RDF>\0"
        )
        .into_bytes()
    }

    /// A metadata document whose only leaf is `dc:title`, spelled exactly as given: the caller
    /// writes the CDATA wrapper or the entity references itself.
    fn rdf_title(title: &str) -> Vec<u8> {
        format!(
            "<rdf:RDF><rdf:Description><dc:title>{title}</dc:title></rdf:Description></rdf:RDF>\0"
        )
        .into_bytes()
    }

    /// Diffs two SWFs whose single metadata tag holds `rdf_title(old)` and `rdf_title(new)`.
    fn diff_title(old: &str, new: &str) -> DiffReport {
        let old = make_swf(vec![Tag::new(code::METADATA, rdf_title(old))]);
        let new = make_swf(vec![Tag::new(code::METADATA, rdf_title(new))]);
        diff_swfs(
            &old,
            &new,
            &DiffOptions { kinds: [DiffKind::Swf].into(), ..Default::default() },
        )
        .unwrap()
    }

    /// A metadata document whose title and date spellings are given by the caller, so a test can
    /// keep one leaf equal while the other changes.
    fn rdf_title_and_date(title: &str, date: &str) -> Vec<u8> {
        format!(
            "<rdf:RDF><rdf:Description><dc:title>{title}</dc:title><dc:date>{date}</dc:date></rdf:Description></rdf:RDF>\0"
        )
        .into_bytes()
    }

    #[test]
    fn only_the_expanded_metadata_tag_is_replaced_by_leaf_fields() {
        let old = make_swf(vec![
            Tag::new(code::METADATA, rdf_metadata("2024-6-21")),
            Tag::new(
                code::METADATA,
                b"<rdf:RDF><rdf:Description>broken\0".to_vec(),
            ),
            Tag::new(code::METADATA, b"plain old\0".to_vec()),
        ]);
        let new = make_swf(vec![
            Tag::new(code::METADATA, rdf_metadata("2026-10-30")),
            Tag::new(
                code::METADATA,
                b"<rdf:RDF><rdf:Description>broken too\0".to_vec(),
            ),
            Tag::new(code::METADATA, b"plain new\0".to_vec()),
        ]);
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                kinds: [DiffKind::Swf].into(),
                ..Default::default()
            },
        )
        .unwrap();
        let fields: Vec<&str> = report
            .swf
            .iter()
            .map(|field| field.field.as_str())
            .collect();
        // Only the tag that actually expanded is replaced by its leaf fields.
        assert!(fields.contains(&"metadata.dc:date"), "{report:#?}");
        assert!(
            !fields.contains(&"metadata"),
            "the expanded raw field is replaced: {report:#?}"
        );
        // A second RDF tag and a non-RDF tag keep their raw fields, so their changes stay visible.
        assert!(fields.contains(&"metadata #2"), "{report:#?}");
        assert!(fields.contains(&"metadata #3"), "{report:#?}");
        assert_eq!(report.summary.modified, fields.len(), "{report:#?}");
    }

    #[test]
    fn truncated_telemetry_uses_the_whole_tag_body() {
        let old = make_swf(vec![Tag::new(code::ENABLE_TELEMETRY, vec![])]);
        let new = make_swf(vec![Tag::new(code::ENABLE_TELEMETRY, vec![0xaa, 0xbb, 0xcc])]);
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions { kinds: [DiffKind::Swf].into(), ..Default::default() },
        )
        .unwrap();
        assert_eq!(report.swf.len(), 1, "{report:#?}");
        assert_eq!(report.swf[0].old, "<truncated:>", "{report:#?}");
        assert_eq!(report.swf[0].new, "<truncated:aabbcc>", "{report:#?}");
    }

    #[test]
    fn rdf_cdata_may_contain_a_greater_than_sign() {
        let doc = |text: &str| {
            format!("<rdf:RDF><rdf:Description><dc:description><![CDATA[{text}]]></dc:description></rdf:Description></rdf:RDF>\0").into_bytes()
        };
        let old = make_swf(vec![Tag::new(code::METADATA, doc("1 < 2 > 0"))]);
        let new = make_swf(vec![Tag::new(code::METADATA, doc("1 < 3 > 0"))]);
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions { kinds: [DiffKind::Swf].into(), ..Default::default() },
        )
        .unwrap();
        assert_eq!(report.swf.len(), 1, "{report:#?}");
        assert_eq!(report.swf[0].field, "metadata.dc:description", "{report:#?}");
        assert_eq!(report.swf[0].old, "1 < 2 > 0", "{report:#?}");
        assert_eq!(report.swf[0].new, "1 < 3 > 0", "{report:#?}");
    }

    #[test]
    fn rdf_cdata_is_literal_while_ordinary_text_decodes_entities() {
        // The same spelling means different text in the two places, so the leaf must differ.
        let report = diff_title("<![CDATA[a &amp; b]]>", "a &amp; b");
        assert_eq!(report.swf.len(), 1, "{report:#?}");
        assert_eq!(report.swf[0].field, "metadata.dc:title", "{report:#?}");
        assert_eq!(report.swf[0].old, "a &amp; b", "{report:#?}");
        assert_eq!(report.swf[0].new, "a & b", "{report:#?}");
    }

    #[test]
    fn rdf_ordinary_text_and_cdata_compare_equal_when_they_mean_the_same_text() {
        // `&amp;` in ordinary text and a literal `&` in CDATA are the same character. Only the
        // date really moved, so the title must not show up as a change and the raw metadata
        // field must still be replaced by the leaves.
        let old = make_swf(vec![Tag::new(
            code::METADATA,
            rdf_title_and_date("a &amp; b", "2024-6-21"),
        )]);
        let new = make_swf(vec![Tag::new(
            code::METADATA,
            rdf_title_and_date("<![CDATA[a & b]]>", "2026-10-30"),
        )]);
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions { kinds: [DiffKind::Swf].into(), ..Default::default() },
        )
        .unwrap();
        assert_eq!(report.swf.len(), 1, "{report:#?}");
        assert_eq!(report.swf[0].field, "metadata.dc:date", "{report:#?}");
        assert!(
            !report.swf.iter().any(|change| change.field.starts_with("metadata.dc:title")),
            "{report:#?}"
        );
    }

    #[test]
    fn rdf_equivalent_text_spellings_are_optional_even_in_repeated_tags() {
        let document = |title, date| make_swf(vec![
            Tag::new(code::METADATA, rdf_title(title)),
            Tag::new(code::METADATA, rdf_metadata(date)),
        ]);
        let old = document("a &amp; b", "&#38;");
        let new = document("<![CDATA[a & b]]>", "&#x26;");
        let mut opts = DiffOptions { kinds: [DiffKind::Swf].into(), ..Default::default() };
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert!(!report.has_differences(), "{report:#?}");
        assert_eq!(report.summary.modified, 0);
        assert_eq!(report.summary.non_semantic_suppressed, 2);

        opts.show_non_semantic = true;
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert_eq!(report.summary.modified, 2);
        assert_eq!(report.swf[0].field, "metadata");
        assert_eq!(report.swf[1].field, "metadata #2");
    }

    #[test]
    fn rdf_equivalence_preserves_whitespace_markup_and_invalid_references() {
        let report = diff_title(" &amp;", "&amp;");
        assert_eq!(report.swf[0].old, " &");
        assert_eq!(report.swf[0].new, "&");
        for text in ["&amp;<!--note-->", "<?note x?>&amp;", "&#+38;", "&#x+26;", "&#X26;"] {
            let report = diff_title(text, "&amp;");
            assert_eq!(report.swf.len(), 1, "{text}: {report:#?}");
            assert_eq!(report.swf[0].field, "metadata", "{text}");
        }
    }

    #[test]
    fn rdf_numeric_character_references_decode_to_their_characters() {
        let report = diff_title("&#38;&#x26;&#60;", "x");
        assert_eq!(report.swf.len(), 1, "{report:#?}");
        assert_eq!(report.swf[0].field, "metadata.dc:title", "{report:#?}");
        assert_eq!(report.swf[0].old, "&&<", "{report:#?}");
        assert_eq!(report.swf[0].new, "x", "{report:#?}");
    }

    #[test]
    fn rdf_unknown_entity_keeps_the_raw_metadata_field() {
        // `&custom;` cannot be decoded, so the document is not expanded leaf by leaf and the
        // changed raw text still shows up instead of the difference disappearing.
        let report = diff_title("&custom;", "x");
        assert_eq!(report.swf.len(), 1, "{report:#?}");
        assert_eq!(report.swf[0].field, "metadata", "{report:#?}");
        assert!(report.swf[0].old.contains("&custom;"), "{report:#?}");
    }

    #[test]
    fn rdf_cdata_keeps_a_greater_than_sign_and_its_entities_literal() {
        // A `>` inside CDATA must not end the section, and `&amp;` inside it stays five
        // characters while the same spelling in ordinary text is one.
        let report = diff_title("<![CDATA[a &amp; b > c]]>", "a &amp; b &gt; c");
        assert_eq!(report.swf.len(), 1, "{report:#?}");
        assert_eq!(report.swf[0].field, "metadata.dc:title", "{report:#?}");
        assert_eq!(report.swf[0].old, "a &amp; b > c", "{report:#?}");
        assert_eq!(report.swf[0].new, "a & b > c", "{report:#?}");
    }

    #[test]
    fn compile_date_is_rendered_with_an_iso_timestamp() {
        // `1718961065576` ms is 2024-06-21T09:11:05Z: the day count is 19 895 and the remaining
        // 33 065 seconds of that day are 09:11:05.
        assert_eq!(compile_date(1_718_961_065_576), "1718961065576 (2024-06-21T09:11:05Z)");
        assert_eq!(compile_date(0), "0 (1970-01-01T00:00:00Z)");
        // A stamp outside the plausible range keeps the bare number instead of a wrong date.
        assert_eq!(compile_date(u64::MAX), u64::MAX.to_string());
    }

    #[test]
    fn filter_without_explicit_kinds_skips_global_swf_and_header_fields() {
        let old = make_swf_at(24.0, vec![Tag::new(code::METADATA, rdf_metadata("2024-6-21"))]);
        let new = make_swf_at(30.0, vec![Tag::new(code::METADATA, rdf_metadata("2026-10-30"))]);

        // A class/asset filter narrows the run to the matching keys; the global header and
        // SWF metadata (compile/date stamps) would only add noise to that report.
        let filtered = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                filter: Some("NonExistent".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(filtered.swf.is_empty(), "{filtered:#?}");
        assert!(filtered.header.is_empty(), "{filtered:#?}");
        assert_eq!(filtered.summary.modified, 0, "{filtered:#?}");

        // An explicit kind still compares the field family the caller asked for.
        let swf = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                kinds: [DiffKind::Swf].into(),
                filter: Some("NonExistent".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            swf.swf.iter().any(|change| change.field == "metadata.dc:date"
                && change.old == "2024-6-21"
                && change.new == "2026-10-30"),
            "{swf:#?}"
        );
        assert!(swf.header.is_empty(), "{swf:#?}");
    }

    #[test]
    fn repeated_rdf_leaf_paths_keep_every_item_with_ordinal_labels() {
        let old = make_swf(vec![Tag::new(code::METADATA, rdf_bag("2024-6-21", "A"))]);
        let new = make_swf(vec![Tag::new(code::METADATA, rdf_bag("2026-10-30", "A2"))]);
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                kinds: [DiffKind::Swf].into(),
                ..Default::default()
            },
        )
        .unwrap();

        // Both `<rdf:li>` items share one path; the first one must not be overwritten by the
        // second, so the changed first item stays visible next to the changed date.
        let first = report
            .swf
            .iter()
            .find(|change| change.field == "metadata.rdf:RDF/rdf:Description/rdf:Bag/rdf:li#1")
            .unwrap_or_else(|| panic!("{report:#?}"));
        assert_eq!((first.old.as_str(), first.new.as_str()), ("A", "A2"), "{report:#?}");
        assert!(
            report.swf.iter().any(|change| change.field == "metadata.dc:date"
                && change.old == "2024-6-21"
                && change.new == "2026-10-30"),
            "{report:#?}"
        );
        // The unchanged second item and the single-path date keep their bare labels.
        assert!(!report.swf.iter().any(|change| change.field.ends_with("rdf:li#2")), "{report:#?}");
        assert_eq!(report.swf.len(), 2, "{report:#?}");
    }

    fn scene_labels_body(scenes: &[(u32, &[u8])], labels: &[(u32, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(scenes.len() as u8);
        for &(offset, name) in scenes {
            body.push(offset as u8);
            body.extend_from_slice(name);
            body.push(0);
        }
        body.push(labels.len() as u8);
        for &(frame, name) in labels {
            body.push(frame as u8);
            body.extend_from_slice(name);
            body.push(0);
        }
        body
    }

    fn swf_only() -> DiffOptions {
        DiffOptions { kinds: [DiffKind::Swf].into(), ..Default::default() }
    }

    #[test]
    fn scene_and_frame_labels_do_not_collide_on_separator_or_escape_text() {
        // Two scenes "A" and "B" used to spell the same joined text as one scene named
        // "A; frame 2: B".
        let two = make_swf(vec![Tag::new(
            code::DEFINE_SCENE_AND_FRAME_LABEL_DATA,
            scene_labels_body(&[(0, b"A"), (1, b"B")], &[]),
        )]);
        let one = make_swf(vec![Tag::new(
            code::DEFINE_SCENE_AND_FRAME_LABEL_DATA,
            scene_labels_body(&[(0, b"A; frame 2: B")], &[]),
        )]);
        let report = diff_swfs(&two, &one, &swf_only()).unwrap();
        assert!(
            report
                .swf
                .iter()
                .any(|f| f.field.ends_with(".scenes") && f.old != f.new),
            "{report:#?}"
        );

        // Backslashes and quotes must not be able to imitate debug escaping either.
        let quoted = make_swf(vec![Tag::new(
            code::DEFINE_SCENE_AND_FRAME_LABEL_DATA,
            scene_labels_body(&[(0, b"\"A\"; frame 2: \"B\"")], &[]),
        )]);
        let report = diff_swfs(&two, &quoted, &swf_only()).unwrap();
        assert!(
            report
                .swf
                .iter()
                .any(|f| f.field.ends_with(".scenes") && f.old != f.new),
            "{report:#?}"
        );

        // Frame labels use the same injective encoding.
        let labels_a = make_swf(vec![Tag::new(
            code::DEFINE_SCENE_AND_FRAME_LABEL_DATA,
            scene_labels_body(&[], &[(0, b"L1"), (1, b"L2")]),
        )]);
        let labels_b = make_swf(vec![Tag::new(
            code::DEFINE_SCENE_AND_FRAME_LABEL_DATA,
            scene_labels_body(&[], &[(0, b"L1; frame 2: L2")]),
        )]);
        let report = diff_swfs(&labels_a, &labels_b, &swf_only()).unwrap();
        assert!(
            report
                .swf
                .iter()
                .any(|f| f.field.ends_with(".frame_labels") && f.old != f.new),
            "{report:#?}"
        );

        // Distinct invalid UTF-8 bytes stay distinct via the raw hash.
        let bad_a = make_swf(vec![Tag::new(
            code::DEFINE_SCENE_AND_FRAME_LABEL_DATA,
            scene_labels_body(&[], &[(0, &[0xff, 0xfe])]),
        )]);
        let bad_b = make_swf(vec![Tag::new(
            code::DEFINE_SCENE_AND_FRAME_LABEL_DATA,
            scene_labels_body(&[], &[(0, &[0x80, 0x81])]),
        )]);
        let report = diff_swfs(&bad_a, &bad_b, &swf_only()).unwrap();
        assert!(
            report
                .swf
                .iter()
                .any(|f| f.field.ends_with(".frame_labels") && f.old != f.new),
            "{report:#?}"
        );

        // Identical valid labels stay silent.
        let same = diff_swfs(&labels_a, &labels_a, &swf_only()).unwrap();
        assert!(!same.has_differences(), "{same:#?}");
    }

    fn import_body(code: u16, url: &[u8], flags: Option<(u8, u8)>, entries: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = url.to_vec();
        body.push(0);
        if code == code::IMPORT_ASSETS2 {
            let (download, has_digest) = flags.unwrap_or((0, 0));
            body.push(download);
            body.push(has_digest);
            if has_digest == 1 {
                body.extend_from_slice(&[0xab; 20]);
            }
        }
        body.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(id, name) in entries {
            body.extend_from_slice(&id.to_le_bytes());
            body.extend_from_slice(name);
            body.push(0);
        }
        body
    }

    fn import_swf(body: Vec<u8>, code: u16) -> Swf {
        make_swf(vec![Tag::new(code, body)])
    }

    #[test]
    fn import_assets_tag_kind_download_and_digest_flags_are_distinguished() {
        // Tag kind only: same url/entries, ImportAssets vs ImportAssets2.
        let old = import_swf(
            import_body(code::IMPORT_ASSETS, b"lib.swf", None, &[(5, b"Hero")]),
            code::IMPORT_ASSETS,
        );
        let new = import_swf(
            import_body(code::IMPORT_ASSETS2, b"lib.swf", Some((0, 0)), &[(5, b"Hero")]),
            code::IMPORT_ASSETS2,
        );
        let report = diff_swfs(&old, &new, &swf_only()).unwrap();
        assert!(
            report.swf.iter().any(|f| f.field == "import_assets.tag_kind" && f.old == "ImportAssets" && f.new == "ImportAssets2"),
            "{report:#?}"
        );

        // Only downloadNow changes.
        let old = import_swf(
            import_body(code::IMPORT_ASSETS2, b"lib.swf", Some((0, 0)), &[(5, b"Hero")]),
            code::IMPORT_ASSETS2,
        );
        let new = import_swf(
            import_body(code::IMPORT_ASSETS2, b"lib.swf", Some((1, 0)), &[(5, b"Hero")]),
            code::IMPORT_ASSETS2,
        );
        let report = diff_swfs(&old, &new, &swf_only()).unwrap();
        assert_eq!(report.swf.len(), 1, "only download_now should differ: {report:#?}");
        assert_eq!(report.swf[0].field, "import_assets.download_now", "{report:#?}");
        assert_eq!((report.swf[0].old.as_str(), report.swf[0].new.as_str()), ("0", "1"));

        // Valid hasDigest 0 -> 1 changes the presence flag and adds the digest field.
        let new_digest = import_swf(
            import_body(code::IMPORT_ASSETS2, b"lib.swf", Some((0, 1)), &[(5, b"Hero")]),
            code::IMPORT_ASSETS2,
        );
        let report = diff_swfs(&old, &new_digest, &swf_only()).unwrap();
        assert!(
            report.swf.iter().any(|f| f.field == "import_assets.has_digest" && f.old == "0" && f.new == "1"),
            "{report:#?}"
        );
        assert!(
            report.swf.iter().any(|f| f.field == "import_assets.sha1"),
            "{report:#?}"
        );

        // Illegal hasDigest values must not silently behave like hasDigest == 0.
        let invalid = import_swf(
            import_body(code::IMPORT_ASSETS2, b"lib.swf", Some((0, 2)), &[(5, b"Hero")]),
            code::IMPORT_ASSETS2,
        );
        let report = diff_swfs(&old, &invalid, &swf_only()).unwrap();
        assert!(report.has_differences(), "{report:#?}");
        assert!(
            report.swf.iter().any(|f| f.field.starts_with("import_assets") && f.new.starts_with("<truncated:")),
            "{report:#?}"
        );

        // Two different illegal flags produce distinct truncated bodies.
        let invalid_three = import_swf(
            import_body(code::IMPORT_ASSETS2, b"lib.swf", Some((0, 3)), &[]),
            code::IMPORT_ASSETS2,
        );
        let report = diff_swfs(&invalid, &invalid_three, &swf_only()).unwrap();
        assert!(report.has_differences(), "{report:#?}");

        // A complete, valid ImportAssets2 body produces no spurious differences.
        let same = diff_swfs(&old, &old, &swf_only()).unwrap();
        assert!(!same.has_differences(), "{same:#?}");
        assert!(same.swf.is_empty(), "{same:#?}");
    }

    #[test]
    fn added_changed_and_removed_unknown_tags_report_differences() {
        let base = make_swf(vec![]);
        let with_unknown = make_swf(vec![Tag::new(777, vec![1, 2, 3, 4])]);
        let changed_unknown = make_swf(vec![Tag::new(777, vec![1, 2, 3, 5])]);
        let two_unknown = make_swf(vec![
            Tag::new(777, vec![1, 2, 3, 4]),
            Tag::new(777, vec![9, 8]),
        ]);
        let two_unknown_changed = make_swf(vec![
            Tag::new(777, vec![1, 2, 3, 4]),
            Tag::new(777, vec![9, 7]),
        ]);

        // Identical unknown tag reports zero differences.
        let same = diff_swfs(&with_unknown, &with_unknown, &DiffOptions::default()).unwrap();
        assert!(!same.has_differences(), "{same:#?}");

        // Added / removed / modified unknown root tags report differences symmetrically.
        for (l, r) in [
            (&base, &with_unknown),
            (&with_unknown, &base),
            (&with_unknown, &changed_unknown),
            (&changed_unknown, &with_unknown),
            (&two_unknown, &two_unknown_changed),
            (&two_unknown_changed, &two_unknown),
        ] {
            let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
            assert!(rep.has_differences(), "{rep:#?}");
            assert!(
                rep.swf.iter().any(|f| f.field.starts_with("unknown_tag.777")),
                "{rep:#?}"
            );
        }

        // A root unknown tag is reported once through swf metadata, not again as frames:root.
        for (l, r) in [(&with_unknown, &changed_unknown), (&changed_unknown, &with_unknown)] {
            let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
            let unknown: Vec<_> = rep
                .swf
                .iter()
                .filter(|f| f.field.starts_with("unknown_tag.777"))
                .collect();
            assert_eq!(unknown.len(), 1, "{rep:#?}");
            assert_eq!(rep.summary.modified, 1, "{rep:#?}");
            assert!(
                rep.assets
                    .iter()
                    .all(|a| !(a.kind == Kind::Frames && a.key == "frames:root")),
                "{rep:#?}"
            );
        }

        // Unknown tag inside a DefineSprite marks that sprite modified.
        let sprite_with = |extra: Option<Tag>| {
            let mut inner = Vec::new();
            if let Some(t) = extra {
                inner.push(t);
            }
            inner.push(Tag::new(code::SHOW_FRAME, vec![]));
            inner.push(Tag::new(code::END, vec![]));
            let mut body = 1u16.to_le_bytes().to_vec(); // character id = 1
            body.extend_from_slice(&1u16.to_le_bytes()); // frame count = 1
            for t in inner {
                let hdr = (t.code << 6) | (t.body.len() as u16);
                body.extend_from_slice(&hdr.to_le_bytes());
                body.extend_from_slice(&t.body);
            }
            make_swf(vec![Tag::new(code::DEFINE_SPRITE, body)])
        };
        let sp_plain = sprite_with(None);
        let sp_unk_a = sprite_with(Some(Tag::new(777, vec![1, 2])));
        let sp_unk_b = sprite_with(Some(Tag::new(777, vec![1, 3])));
        assert!(!diff_swfs(&sp_unk_a, &sp_unk_a, &DiffOptions::default()).unwrap().has_differences());
        for (l, r) in [
            (&sp_plain, &sp_unk_a),
            (&sp_unk_a, &sp_plain),
            (&sp_unk_a, &sp_unk_b),
            (&sp_unk_b, &sp_unk_a),
        ] {
            let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
            assert!(rep.has_differences(), "sprite unknown tag must differ: {rep:#?}");
            assert!(
                rep.assets.iter().any(|asset| asset.kind == Kind::Sprites),
                "sprite unknown tag must still affect the sprite timeline: {rep:#?}"
            );
        }
    }

    fn sprite_with_extra_tag(id: u16, extra: Option<Tag>) -> Swf {
        let mut inner = Vec::new();
        if let Some(t) = extra {
            inner.push(t);
        }
        inner.push(Tag::new(code::SHOW_FRAME, vec![]));
        inner.push(Tag::new(code::END, vec![]));
        let mut body = id.to_le_bytes().to_vec();
        body.extend_from_slice(&1u16.to_le_bytes());
        for t in inner {
            let hdr = (t.code << 6) | (t.body.len() as u16);
            body.extend_from_slice(&hdr.to_le_bytes());
            body.extend_from_slice(&t.body);
        }
        make_swf(vec![Tag::new(code::DEFINE_SPRITE, body)])
    }

    #[test]
    fn named_unhandled_root_tags_report_add_modify_remove_duplicates_and_empty() {
        let unhandled = [
            1000u16, 1002, 1003, 1004, 25, 29, 31, 38, 42, 49, 51, 52, 85,
        ];
        let base = make_swf(vec![]);
        for tag_code in unhandled {
            let added = make_swf(vec![Tag::new(tag_code, vec![1, 2, 3, 4])]);
            let changed = make_swf(vec![Tag::new(tag_code, vec![1, 2, 3, 5])]);
            let empty = make_swf(vec![Tag::new(tag_code, vec![])]);
            let field = format!("unknown_tag.{tag_code}");
            for opts in [DiffOptions::default(), swf_only()] {
                for (label, l, r) in [
                    ("added", &base, &added),
                    ("removed", &added, &base),
                    ("modified", &added, &changed),
                    ("modified reversed", &changed, &added),
                    ("empty added", &base, &empty),
                    ("empty removed", &empty, &base),
                ] {
                    let rep = diff_swfs(l, r, &opts).unwrap();
                    assert!(rep.has_differences(), "{tag_code} {label}: {rep:#?}");
                    assert!(
                        rep.swf.iter().any(|f| f.field.starts_with(&field)),
                        "{tag_code} {label} must report {field}: {rep:#?}"
                    );
                }
                let same = diff_swfs(&added, &added, &opts).unwrap();
                assert!(!same.has_differences(), "{tag_code} same: {same:#?}");
            }
        }

        // Changing the content of tag 1000 and a second duplicate must both be visible.
        let dup_a = make_swf(vec![
            Tag::new(code::GFX_EXPORTER_INFO, vec![1, 2, 3, 4]),
            Tag::new(code::GFX_EXPORTER_INFO, vec![9, 8]),
        ]);
        let dup_b = make_swf(vec![
            Tag::new(code::GFX_EXPORTER_INFO, vec![1, 2, 3, 4]),
            Tag::new(code::GFX_EXPORTER_INFO, vec![9, 7]),
        ]);
        for (l, r) in [(&dup_a, &dup_b), (&dup_b, &dup_a)] {
            let rep = diff_swfs(l, r, &swf_only()).unwrap();
            assert!(rep.has_differences(), "{rep:#?}");
            assert!(
                rep.swf
                    .iter()
                    .any(|f| f.field.starts_with("unknown_tag.1000 #2")),
                "{rep:#?}"
            );
        }
        let gfx_only = make_swf(vec![Tag::new(code::GFX_EXPORTER_INFO, vec![1, 2, 3, 4])]);
        let gfx_changed = make_swf(vec![Tag::new(code::GFX_EXPORTER_INFO, vec![1, 2, 3, 5])]);
        let rep = diff_swfs(&gfx_only, &gfx_changed, &swf_only()).unwrap();
        assert!(rep.swf.iter().any(|f| f.field == "unknown_tag.1000" && f.old != f.new), "{rep:#?}");
    }

    #[test]
    fn named_unhandled_tags_inside_define_sprite_change_sprite_asset() {
        for tag_code in [1000u16, 1002, 1003, 1004, 42, 85] {
            let plain = sprite_with_extra_tag(1, None);
            let added = sprite_with_extra_tag(1, Some(Tag::new(tag_code, vec![1, 2])));
            let changed = sprite_with_extra_tag(1, Some(Tag::new(tag_code, vec![1, 3])));
            for (label, l, r) in [
                ("added", &plain, &added),
                ("removed", &added, &plain),
                ("modified", &added, &changed),
                ("modified reversed", &changed, &added),
            ] {
                let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
                assert!(rep.has_differences(), "{tag_code} {label}: {rep:#?}");
                assert!(
                    rep.assets.iter().any(|asset| asset.kind == Kind::Sprites
                        && matches!(asset.change, AssetChange::Modified { .. })),
                    "{tag_code} {label} must mark sprite modified: {rep:#?}"
                );
            }
            let same = diff_swfs(&added, &added, &DiffOptions::default()).unwrap();
            assert!(!same.has_differences(), "{tag_code} same: {same:#?}");
        }
    }

    #[test]
    fn covered_tags_never_emit_unknown_tag_fields() {
        let file_attrs_a = make_swf(vec![Tag::new(code::FILE_ATTRIBUTES, vec![0, 0, 0, 0])]);
        let file_attrs_b = make_swf(vec![Tag::new(code::FILE_ATTRIBUTES, vec![0x40, 0, 0, 0])]);
        let rep = diff_swfs(&file_attrs_a, &file_attrs_b, &DiffOptions::default()).unwrap();
        assert!(rep.has_differences(), "{rep:#?}");
        assert!(
            rep.swf.iter().all(|f| !f.field.starts_with("unknown_tag.")),
            "covered FileAttributes reported as unknown: {rep:#?}"
        );

        let binary_a = make_swf(vec![Tag::new(
            code::DEFINE_BINARY_DATA,
            vec![3, 0, 0, 0, 0, 0, 1],
        )]);
        let binary_b = make_swf(vec![Tag::new(
            code::DEFINE_BINARY_DATA,
            vec![3, 0, 0, 0, 0, 0, 2],
        )]);
        let rep = diff_swfs(&binary_a, &binary_b, &DiffOptions::default()).unwrap();
        assert!(rep.has_differences(), "{rep:#?}");
        assert!(
            rep.swf.iter().all(|f| !f.field.starts_with("unknown_tag.")),
            "covered DefineBinaryData reported as unknown: {rep:#?}"
        );

        for tag_code in [
            code::GFX_DEFINE_EXTERNAL_IMAGE,
            code::GFX_DEFINE_EXTERNAL_IMAGE2,
            code::GFX_DEFINE_SUB_IMAGE,
            code::GFX_DEFINE_EXTERNAL_SOUND,
            code::GFX_DEFINE_EXTERNAL_STREAM_SOUND,
            code::GFX_DEFINE_COMPACTED_FONT,
        ] {
            let body = |last: u8| {
                let mut bytes = 1u16.to_le_bytes().to_vec();
                bytes.extend_from_slice(&[2, 0, 0, 0, 0, 0, last]);
                bytes
            };
            let old = make_swf(vec![Tag::new(tag_code, body(1))]);
            let new = make_swf(vec![Tag::new(tag_code, body(2))]);
            let rep = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
            assert!(rep.has_differences(), "{tag_code}: {rep:#?}");
            assert!(
                rep.swf.iter().all(|f| !f.field.starts_with("unknown_tag.")),
                "covered GFx tag {tag_code} reported as unknown: {rep:#?}"
            );
            assert!(
                rep.assets.iter().any(|asset| matches!(asset.change, AssetChange::Modified { .. })),
                "covered GFx tag {tag_code} must be compared as an asset: {rep:#?}"
            );
        }

        // END is framing, never reported as unknown_tag.0.
        let plain = make_swf(vec![]);
        let rep = diff_swfs(&plain, &plain, &DiffOptions::default()).unwrap();
        assert!(rep.swf.iter().all(|f| !f.field.starts_with("unknown_tag.0")), "{rep:#?}");
    }
}
