//! Diffing of DoABC / DoABC2 container metadata: tag kind, flags, name, and the parsed ABC
//! payload's version and entry point.
//!
//! Containers are paired by name (+ ordinal) when named, and by exact raw bytes first, then
//! original order, when unnamed — so an insertion at the front cannot shift every later
//! container onto a different partner.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::abc::{tag_name_range, Abc, ParseNotes};
use crate::io::Reader;
use crate::tags::{code, Tag};
use crate::Swf;

use super::super::tag_meta::raw_tag_digest;
use super::super::util::{diff_field_maps, finalize_hex, hash_hex, matches_filter};
use super::super::{
    AbcMetaChange, AbcMetaDiff, DiffOptions, DiffReport, FieldChange,
    ScriptIncomplete,
};

#[derive(Clone, PartialEq, Eq)]
enum AbcPlacement {
    Frame(usize),
    AfterLastShowFrame,
    NoShowFrame,
    Nested(Vec<usize>),
}

impl AbcPlacement {
    fn label(&self) -> String {
        match self {
            Self::Frame(n) => format!("frame {n}"),
            Self::AfterLastShowFrame => "after last ShowFrame".to_string(),
            Self::NoShowFrame => "no ShowFrame".to_string(),
            Self::Nested(path) => format!("nested {}", abc_path_label(path)),
        }
    }
}

struct AbcContainer<'a> {
    path: Vec<usize>,
    tag: &'a Tag,
    abc_order: usize,
    placement: AbcPlacement,
}

struct AbcIncompleteEntry {
    location: String,
    doabc2_name: Option<String>,
    raw_hash: [u8; 32],
    reason: String,
}

pub(super) fn diff(
    old: &Swf,
    new: &Swf,
    opts: &DiffOptions,
    report: &mut DiffReport,
) {
    // Script diffing is not wired into this PR; record incomplete ABC containers here so
    // corrupt or unconfirmable payloads always surface. When scripts are added, gate this on
    // `!includes(opts, DiffKind::Export(Kind::Scripts))` so full runs do not duplicate entries.
    let record_incomplete = true;
    let mut old_incomplete = Vec::new();
    let mut new_incomplete = Vec::new();

    let mut old_containers = collect_abc_containers(old);
    let mut new_containers = collect_abc_containers(new);

    // Collect all paired named and unnamed containers before emitting so we can detect
    // relative execution-order swaps across the full container list without flagging
    // order-preserving insertions at the front.
    let mut entries: Vec<(Option<AbcContainer<'_>>, Option<AbcContainer<'_>>, String)> = Vec::new();

    // Named DoABC2 containers keep the existing name+ordinal attribution.
    let named_keys: BTreeSet<(String, usize)> = old_containers
        .keys()
        .chain(new_containers.keys())
        .filter(|(name, _)| !name.is_empty())
        .cloned()
        .collect();
    for key in named_keys {
        let old_c = old_containers.remove(&key);
        let new_c = new_containers.remove(&key);
        let location = format_abc_location(
            &key,
            new_c.as_ref().or(old_c.as_ref()).map(|c| c.path.as_slice()),
        );
        entries.push((old_c, new_c, location));
    }

    // Unnamed DoABC/DoABC2 containers: lock byte-identical raw containers first, so an
    // insertion or deletion at the front cannot shift every later container onto a
    // different partner. The leftovers are attributed in their original order.
    let old_unnamed: Vec<AbcContainer<'_>> = old_containers
        .into_iter()
        .filter(|((name, _), _)| name.is_empty())
        .map(|(_, container)| container)
        .collect();
    let new_unnamed: Vec<AbcContainer<'_>> = new_containers
        .into_iter()
        .filter(|((name, _), _)| name.is_empty())
        .map(|(_, container)| container)
        .collect();
    for (old_c, new_c) in pair_unnamed_abc(old_unnamed, new_unnamed) {
        let location = unnamed_abc_location(old_c.as_ref(), new_c.as_ref());
        entries.push((old_c, new_c, location));
    }

    let reordered = inverted_order_indices(&entries);

    for (idx, (old_c, new_c, location)) in entries.into_iter().enumerate() {
        let emit_diff = matches_filter(opts, &location);
        if !emit_diff && !record_incomplete {
            continue;
        }
        emit_abc_diff(
            old_c.as_ref(),
            new_c.as_ref(),
            &location,
            reordered.contains(&idx),
            emit_diff,
            record_incomplete,
            &mut old_incomplete,
            &mut new_incomplete,
            report,
        );
    }

    if record_incomplete && (!old_incomplete.is_empty() || !new_incomplete.is_empty()) {
        pair_abc_incomplete(&old_incomplete, &new_incomplete, report);
        report
            .incomplete
            .sort_by(|a, b| (&a.location, &a.side, &a.reason).cmp(&(&b.location, &b.side, &b.reason)));
    }
}

/// Exact raw-container identity: identical tag kind, body, and retained tag-header metadata.
fn same_raw_abc_container(a: &AbcContainer<'_>, b: &AbcContainer<'_>) -> bool {
    raw_tag_digest(a.tag) == raw_tag_digest(b.tag)
}

/// The lookup key of one unnamed ABC container: its digest, its code (disambiguating tags with
/// equal bodies), and the exact bytes. The digest follows `CanonEncoder`'s domain-six framing.
/// The digest only buckets candidates; the exact bytes establish identity.
type AbcCandidateKey<'a> = ([u8; 32], u16, &'a [u8]);

/// Pairs unnamed containers by exact raw bytes first, then by original order so
/// added/removed entries stay on the side and path where they actually occurred.
fn pair_unnamed_abc<'a>(
    old: Vec<AbcContainer<'a>>,
    new: Vec<AbcContainer<'a>>,
) -> Vec<(Option<AbcContainer<'a>>, Option<AbcContainer<'a>>)> {
    // The digest only buckets candidates; the exact code and body slice in the key
    // establish identity, so a digest collision cannot pair different containers.
    let mut new_by_key: BTreeMap<AbcCandidateKey<'a>, VecDeque<usize>> = BTreeMap::new();
    for (i, new_c) in new.iter().enumerate() {
        new_by_key
            .entry(abc_candidate_key(new_c))
            .or_default()
            .push_back(i);
    }

    let mut new_slots: Vec<Option<AbcContainer<'a>>> = new.into_iter().map(Some).collect();
    let mut pairs = Vec::new();
    let mut old_left = Vec::new();

    for old_c in old {
        let key = abc_candidate_key(&old_c);
        let hit = new_by_key.get_mut(&key).and_then(|slots| slots.pop_front());
        match hit {
            Some(i) => pairs.push((Some(old_c), new_slots[i].take())),
            None => old_left.push(old_c),
        }
    }

    let mut new_left: VecDeque<AbcContainer<'a>> = new_slots.into_iter().flatten().collect();
    for old_c in old_left {
        pairs.push((Some(old_c), new_left.pop_front()));
    }
    for new_c in new_left {
        pairs.push((None, Some(new_c)));
    }
    pairs
}

fn abc_candidate_key<'a>(c: &AbcContainer<'a>) -> ([u8; 32], u16, &'a [u8]) {
    let tag: &'a Tag = c.tag;
    let code_bytes = u32::from(tag.code).to_le_bytes();
    let len_bytes = (tag.body.len() as u64).to_le_bytes();
    let chunks: [&[u8]; 4] = [&[1, 6], &code_bytes, &len_bytes, &tag.body];
    #[cfg(feature = "diff-xxh3")]
    let digest = {
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        for chunk in chunks {
            hasher.update(chunk);
        }
        let mut key = [0; 32];
        key[..16].copy_from_slice(&hasher.digest128().to_le_bytes());
        key
    };
    #[cfg(not(feature = "diff-xxh3"))]
    let digest = {
        let mut hasher = blake3::Hasher::new();
        for chunk in chunks {
            hasher.update(chunk);
        }
        *hasher.finalize().as_bytes()
    };
    (digest, tag.code, tag.body.as_slice())
}

fn unnamed_abc_location(
    old_c: Option<&AbcContainer<'_>>,
    new_c: Option<&AbcContainer<'_>>,
) -> String {
    match (old_c, new_c) {
        (Some(oc), Some(nc)) if oc.path != nc.path => {
            let a = abc_path_label(&oc.path);
            let b = abc_path_label(&nc.path);
            if a <= b { format!("{a}<->{b}") } else { format!("{b}<->{a}") }
        }
        _ => {
            let path = new_c
                .or(old_c)
                .map_or(&[][..], |c| c.path.as_slice());
            abc_path_label(path)
        }
    }
}

fn push_incomplete_if_failed(
    container: &AbcContainer<'_>,
    info: &AbcContainerInfo,
    out: &mut Vec<AbcIncompleteEntry>,
) {
    if let Some(reason) = &info.parse_error {
        out.push(AbcIncompleteEntry {
            location: abc_path_label(&container.path),
            doabc2_name: info.name.as_deref().filter(|n| !n.is_empty()).map(str::to_owned),
            raw_hash: info.raw_hash,
            reason: reason.clone(),
        });
    }
}

fn incomplete_pair_pass(
    old_side: &[AbcIncompleteEntry],
    new_side: &[AbcIncompleteEntry],
    used_old: &mut [bool],
    used_new: &mut [bool],
    pairs: &mut Vec<(Option<usize>, Option<usize>)>,
    matches: impl Fn(&AbcIncompleteEntry, &AbcIncompleteEntry) -> bool,
) {
    let mut order: Vec<_> = (0..old_side.len()).filter(|&i| !used_old[i]).collect();
    order.sort_by_key(|&i| &old_side[i].location);
    for oi in order {
        let a = &old_side[oi];
        let Some(ni) = new_side
            .iter()
            .enumerate()
            .filter(|&(ni, b)| !used_new[ni] && matches(a, b))
            .min_by(|(ni, a), (nj, b)| a.location.cmp(&b.location).then_with(|| ni.cmp(nj)))
            .map(|(ni, _)| ni)
        else {
            continue;
        };
        used_old[oi] = true;
        used_new[ni] = true;
        pairs.push((Some(oi), Some(ni)));
    }
}

fn pair_abc_incomplete(
    old_side: &[AbcIncompleteEntry],
    new_side: &[AbcIncompleteEntry],
    report: &mut DiffReport,
) {
    let mut used_old = vec![false; old_side.len()];
    let mut used_new = vec![false; new_side.len()];
    let mut pairs: Vec<(Option<usize>, Option<usize>)> = Vec::new();

    incomplete_pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        a.raw_hash == b.raw_hash && b.location == a.location
    });
    incomplete_pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        a.raw_hash == b.raw_hash
    });
    incomplete_pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        a.doabc2_name.is_some() && b.doabc2_name == a.doabc2_name && b.location == a.location
    });
    incomplete_pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        a.doabc2_name.is_some() && b.doabc2_name == a.doabc2_name
    });
    incomplete_pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        b.location == a.location
    });

    for (oi, &used) in used_old.iter().enumerate() {
        if !used {
            pairs.push((Some(oi), None));
        }
    }
    for (ni, &used) in used_new.iter().enumerate() {
        if !used {
            pairs.push((None, Some(ni)));
        }
    }

    for (oi, ni) in pairs {
        match (oi, ni) {
            (Some(oi), Some(ni)) => {
                let (a, b) = (&old_side[oi], &new_side[ni]);
                let location = if a.location == b.location {
                    a.location.clone()
                } else if a.location <= b.location {
                    format!("{}<->{}", a.location, b.location)
                } else {
                    format!("{}<->{}", b.location, a.location)
                };
                let reason = if a.reason == b.reason {
                    a.reason.clone()
                } else if a.reason <= b.reason {
                    format!("{} / {}", a.reason, b.reason)
                } else {
                    format!("{} / {}", b.reason, a.reason)
                };
                report.incomplete.push(ScriptIncomplete {
                    side: "both".into(),
                    location,
                    reason,
                    raw_bytes_differ: Some(a.raw_hash != b.raw_hash),
                });
            }
            (Some(oi), None) => {
                let a = &old_side[oi];
                report.incomplete.push(ScriptIncomplete {
                    side: "old".into(),
                    location: a.location.clone(),
                    reason: a.reason.clone(),
                    raw_bytes_differ: None,
                });
            }
            (None, Some(ni)) => {
                let b = &new_side[ni];
                report.incomplete.push(ScriptIncomplete {
                    side: "new".into(),
                    location: b.location.clone(),
                    reason: b.reason.clone(),
                    raw_bytes_differ: None,
                });
            }
            (None, None) => {}
        }
    }
}

/// Returns the entry indices whose paired containers invert relative execution order with at
/// least one other paired container. Inserting or deleting containers without swapping existing
/// ones produces zero inversions, while any swap flags the swapped containers symmetrically.
fn inverted_order_indices(
    entries: &[(Option<AbcContainer<'_>>, Option<AbcContainer<'_>>, String)],
) -> BTreeSet<usize> {
    let paired: Vec<(usize, usize, usize)> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, (old_c, new_c, _))| {
            Some((idx, old_c.as_ref()?.abc_order, new_c.as_ref()?.abc_order))
        })
        .collect();
    let mut reordered = BTreeSet::new();
    for i in 0..paired.len() {
        let (idx_i, old_i, new_i) = paired[i];
        for &(idx_j, old_j, new_j) in &paired[i + 1..] {
            if (old_i < old_j && new_i > new_j) || (old_i > old_j && new_i < new_j) {
                reordered.insert(idx_i);
                reordered.insert(idx_j);
            }
        }
    }
    reordered
}

#[allow(clippy::too_many_arguments)]
fn emit_abc_diff(
    old_c: Option<&AbcContainer<'_>>,
    new_c: Option<&AbcContainer<'_>>,
    location: &str,
    order_changed: bool,
    emit_diff: bool,
    record_incomplete: bool,
    old_incomplete: &mut Vec<AbcIncompleteEntry>,
    new_incomplete: &mut Vec<AbcIncompleteEntry>,
    report: &mut DiffReport,
) {
    match (old_c, new_c) {
        (Some(old_c), Some(new_c)) => {
            let placement_changed = old_c.placement != new_c.placement;
            // Fast-path: identical raw DoABC/DoABC2 tag bytes at the same placement and relative
            // order skip ABC parsing when Scripts handles incomplete diagnostics. When `Scripts`
            // is disabled (`--kinds abc`), still parse once so identical corrupt containers
            // surface as incomplete.
            if same_raw_abc_container(old_c, new_c) {
                if record_incomplete {
                    let info = inspect_abc_container(old_c.tag);
                    push_incomplete_if_failed(old_c, &info, old_incomplete);
                    push_incomplete_if_failed(new_c, &info, new_incomplete);
                }
                if !emit_diff || (!placement_changed && !order_changed) {
                    return;
                }
                let mut old_fields = BTreeMap::new();
                let mut new_fields = BTreeMap::new();
                if placement_changed {
                    old_fields.insert("placement".to_string(), old_c.placement.label());
                    new_fields.insert("placement".to_string(), new_c.placement.label());
                }
                if order_changed {
                    old_fields.insert("order".to_string(), format!("#{}", old_c.abc_order + 1));
                    new_fields.insert("order".to_string(), format!("#{}", new_c.abc_order + 1));
                }
                let details = diff_field_maps(&old_fields, &new_fields);
                if !details.is_empty() {
                    report.abc.push(AbcMetaDiff {
                        location: location.to_string(),
                        change: AbcMetaChange::Modified { details },
                    });
                    report.summary.modified += 1;
                }
                return;
            }
            let old_info = inspect_abc_container(old_c.tag);
            let new_info = inspect_abc_container(new_c.tag);
            if record_incomplete {
                push_incomplete_if_failed(old_c, &old_info, old_incomplete);
                push_incomplete_if_failed(new_c, &new_info, new_incomplete);
            }
            if !emit_diff {
                return;
            }

            let mut old_fields = old_info.header_fields();
            let mut new_fields = new_info.header_fields();
            // Only compare ABC-level fields when both sides parsed cleanly; a failed parse
            // is reported in `[incomplete]` without fabricating empty diffs.
            if let (Some(a), Some(b)) = (&old_info.abc, &new_info.abc) {
                a.insert_into(&mut old_fields);
                b.insert_into(&mut new_fields);
            }
            if placement_changed {
                old_fields.insert("placement".to_string(), old_c.placement.label());
                new_fields.insert("placement".to_string(), new_c.placement.label());
            }
            if order_changed {
                old_fields.insert("order".to_string(), format!("#{}", old_c.abc_order + 1));
                new_fields.insert("order".to_string(), format!("#{}", new_c.abc_order + 1));
            }

            let details = diff_field_maps(&old_fields, &new_fields);
            if !details.is_empty() {
                report.abc.push(AbcMetaDiff {
                    location: location.to_string(),
                    change: AbcMetaChange::Modified { details },
                });
                report.summary.modified += 1;
            }
        }
        (None, Some(new_c)) => {
            let info = inspect_abc_container(new_c.tag);
            if record_incomplete {
                push_incomplete_if_failed(new_c, &info, new_incomplete);
            }
            if !emit_diff {
                return;
            }
            let mut fields = info.header_fields();
            if let Some(abc) = &info.abc {
                abc.insert_into(&mut fields);
            }
            let details = fields
                .into_iter()
                .map(|(field, new)| FieldChange {
                    field,
                    old: String::new(),
                    new,
                })
                .collect();
            report.abc.push(AbcMetaDiff {
                location: location.to_string(),
                change: AbcMetaChange::Added { details },
            });
            report.summary.added += 1;
        }
        (Some(old_c), None) => {
            let info = inspect_abc_container(old_c.tag);
            if record_incomplete {
                push_incomplete_if_failed(old_c, &info, old_incomplete);
            }
            if !emit_diff {
                return;
            }
            let mut fields = info.header_fields();
            if let Some(abc) = &info.abc {
                abc.insert_into(&mut fields);
            }
            let details = fields
                .into_iter()
                .map(|(field, old)| FieldChange {
                    field,
                    old,
                    new: String::new(),
                })
                .collect();
            report.abc.push(AbcMetaDiff {
                location: location.to_string(),
                change: AbcMetaChange::Removed { details },
            });
            report.summary.removed += 1;
        }
        (None, None) => {}
    }
}

/// Strict DoABC2 name: only a NUL-terminated header yields a name. An EOF-terminated name
/// makes every byte after it untrustable, so it maps to the unnamed/raw bucket just like the
/// full inventory's `AbcView::name()` does.
fn strict_abc2_name(tag: &Tag) -> Option<String> {
    let (start, len) = tag_name_range(tag)?;
    let raw = &tag.body[start..start + len];
    Some(String::from_utf8_lossy(raw).into_owned())
}

fn collect_abc_containers(swf: &Swf) -> BTreeMap<(String, usize), AbcContainer<'_>> {
    let mut out = BTreeMap::new();
    let mut ordinals: BTreeMap<String, usize> = BTreeMap::new();
    let total_root_show_frames = swf
        .timeline
        .tags
        .iter()
        .filter(|t| t.code == code::SHOW_FRAME)
        .count();
    let mut root_show_frames_seen = 0usize;
    let mut abc_order = 0usize;
    swf.walk(|path, tag| {
        if path.len() == 1 && tag.code == code::SHOW_FRAME {
            root_show_frames_seen += 1;
            return;
        }
        if tag.code != code::DO_ABC && tag.code != code::DO_ABC2 {
            return;
        }
        let placement = if path.len() == 1 {
            if total_root_show_frames == 0 {
                AbcPlacement::NoShowFrame
            } else if root_show_frames_seen < total_root_show_frames {
                AbcPlacement::Frame(root_show_frames_seen + 1)
            } else {
                AbcPlacement::AfterLastShowFrame
            }
        } else {
            AbcPlacement::Nested(path.to_vec())
        };
        let name = if tag.code == code::DO_ABC2 {
            strict_abc2_name(tag).unwrap_or_default()
        } else {
            String::new()
        };
        let ord = ordinals.entry(name.clone()).or_insert(0);
        let key = (name, *ord);
        *ord += 1;
        let order = abc_order;
        abc_order += 1;
        out.insert(
            key,
            AbcContainer {
                path: path.to_vec(),
                tag,
                abc_order: order,
                placement,
            },
        );
    });
    out
}

fn format_abc_location(key: &(String, usize), path: Option<&[usize]>) -> String {
    if !key.0.is_empty() {
        if key.1 == 0 {
            key.0.clone()
        } else {
            format!("{} #{}", key.0, key.1 + 1)
        }
    } else if let Some(path) = path {
        abc_path_label(path)
    } else {
        format!("abc #{}", key.1 + 1)
    }
}

fn abc_path_label(path: &[usize]) -> String {
    format!(
        "[{}]",
        path.iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join("/")
    )
}

struct AbcContainerInfo {
    tag_kind: &'static str,
    flags: Option<String>,
    name: Option<String>,
    name_raw_hash: Option<String>,
    abc: Option<AbcPayloadInfo>,
    parse_error: Option<String>,
    raw_hash: [u8; 32],
}

struct AbcPayloadInfo {
    version: String,
    entry_point: String,
    lossy_strings: Option<String>,
}

impl AbcContainerInfo {
    fn header_fields(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        map.insert("tag_kind".to_string(), self.tag_kind.to_string());
        if let Some(flags) = &self.flags {
            map.insert("flags".to_string(), flags.clone());
        }
        if let Some(name) = &self.name {
            map.insert("name".to_string(), name.clone());
        }
        if let Some(raw) = &self.name_raw_hash {
            map.insert("name_raw_hash".to_string(), raw.clone());
        }
        map
    }
}

impl AbcPayloadInfo {
    fn insert_into(&self, map: &mut BTreeMap<String, String>) {
        map.insert("version".to_string(), self.version.clone());
        map.insert("entry_point".to_string(), self.entry_point.clone());
        if let Some(lossy) = &self.lossy_strings {
            map.insert("lossy_strings".to_string(), lossy.clone());
        }
    }
}

fn inspect_abc_container(tag: &Tag) -> AbcContainerInfo {
    let tag_kind = if tag.code == code::DO_ABC2 {
        "DoABC2"
    } else {
        "DoABC"
    };
    let flags = if tag.code == code::DO_ABC2 {
        Reader::new(&tag.body).u32().ok().map(format_abc_flags)
    } else {
        None
    };

    let (name, name_raw_hash, raw_abc) = match tag.code {
        code::DO_ABC => (None, None, Some(&tag.body[..])),
        code::DO_ABC2 => {
            if let Some((start, len)) = tag_name_range(tag) {
                let raw_name = &tag.body[start..start + len];
                let (decoded, raw_hash) = match std::str::from_utf8(raw_name) {
                    Ok(s) => (s.to_owned(), None),
                    Err(_) => (
                        String::from_utf8_lossy(raw_name).into_owned(),
                        Some(hash_hex(raw_name)),
                    ),
                };
                (Some(decoded), raw_hash, Some(&tag.body[start + len + 1..]))
            } else {
                // Match the full inventory: an unreadable header has no trustworthy name and
                // keeps only the raw tag bytes, never the lenient `tag_abc` fallback.
                (None, None, None)
            }
        }
        _ => (None, None, None),
    };

    // Share the full inventory's raw-container digest so tag kind, header encoding, declared
    // length, truncation flag, and body all match between `--kinds abc` and full runs.
    let raw_hash = raw_tag_digest(tag);
    let (abc, mut parse_error) = match raw_abc {
        Some(bytes) => {
            let (res, notes) = Abc::parse_with_notes(bytes);
            match res {
                Ok(parsed) => (
                    Some(AbcPayloadInfo {
                        version: format!("{}.{}", parsed.major, parsed.minor),
                        entry_point: entry_point_label(&parsed),
                        lossy_strings: lossy_strings_digest(bytes, &notes),
                    }),
                    None,
                ),
                Err(e) => (None, Some(format!("ABC failed to parse: {e}"))),
            }
        }
        None => (
            None,
            Some("ABC failed to parse: DoABC2 flags/name header is not readable".into()),
        ),
    };

    // Mirror the full inventory: a tag cut off by its declared length or carrying a truncation
    // error is incomplete even when the retained ABC bytes happen to parse on their own.
    if parse_error.is_none() && (tag.declared_len.is_some() || tag.error.is_some()) {
        parse_error =
            Some("ABC coverage is incomplete because the tag or its references are damaged".into());
    }

    AbcContainerInfo {
        tag_kind,
        flags,
        name,
        name_raw_hash,
        abc,
        parse_error,
        raw_hash,
    }
}

fn format_abc_flags(flags: u32) -> String {
    if flags == 0 {
        "none".to_string()
    } else if flags == 1 {
        "LazyInitialize".to_string()
    } else if flags & 1 != 0 {
        format!("LazyInitialize | 0x{:08x}", flags & !1)
    } else {
        format!("0x{flags:08x}")
    }
}

fn entry_point_label(abc: &Abc) -> String {
    let Some(script) = abc.scripts.last() else {
        return "<none>".to_string();
    };
    if script.traits.is_empty() {
        let init_name = abc
            .methods
            .get(script.init)
            .and_then(|m| abc.constants.string(m.name))
            .filter(|s| !s.is_empty())
            .unwrap_or("<script_init>");
        return format!("init {init_name}");
    }
    script
        .traits
        .iter()
        .map(|t| format!("{} {}", t.kind_name(), abc.multiname_pcode(t.name)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn lossy_strings_digest(abc_bytes: &[u8], notes: &ParseNotes) -> Option<String> {
    if notes.lossy_strings.is_empty() {
        return None;
    }
    let mut hasher = blake3::Hasher::new();
    for &(pool_idx, offset, len) in &notes.lossy_strings {
        hasher.update(&(pool_idx as u64).to_le_bytes());
        let raw = abc_bytes.get(offset..offset + len).unwrap_or(&[]);
        hasher.update(&(raw.len() as u64).to_le_bytes());
        hasher.update(raw);
    }
    Some(format!(
        "{} (blake3 {})",
        notes.lossy_strings.len(),
        finalize_hex(hasher)
    ))
}

#[cfg(test)]
mod tests {
    use super::{abc_candidate_key, AbcContainer};
    use crate::diff::digest;
    use crate::diff::encoder::CanonEncoder;
    use crate::tags::{code, Tag};

    #[test]
    fn candidate_digest_keeps_the_versioned_encoding_without_a_body_copy() {
        for payload in [b"unnamed ABC bytes".to_vec(), vec![0xab; 512]] {
            let tag = Tag::new(code::DO_ABC2, payload);
            let container = AbcContainer {
                path: vec![],
                tag: &tag,
                abc_order: 0,
                placement: super::AbcPlacement::Frame(1),
            };
            let mut bytes = Vec::new();
            let mut encoder = CanonEncoder::new(&mut bytes, 6);
            encoder.u32(u32::from(tag.code));
            encoder.bytes(&tag.body);
            let (digest, tag_code, body) = abc_candidate_key(&container);
            assert_eq!(digest, digest::candidate(&bytes));
            assert_eq!(tag_code, tag.code);
            assert_eq!(body, tag.body);
        }
    }
}

#[cfg(test)]
mod abc_container_tests {
    use crate::diff::{diff_swfs, DiffKind, DiffOptions};
    use crate::tags::{code, Tag};
    use crate::types::Rect;
    use crate::{Compression, SaveOptions, Swf};

    fn make_swf(tags: Vec<Tag>) -> Swf {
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
            24.0,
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

    fn do_abc2(flags: u32, name: &[u8], abc: &[u8]) -> Tag {
        let mut body = flags.to_le_bytes().to_vec();
        body.extend_from_slice(name);
        body.push(0);
        body.extend_from_slice(abc);
        Tag::new(code::DO_ABC2, body)
    }

    fn do_abc(abc: &[u8]) -> Tag {
        Tag::new(code::DO_ABC, abc.to_vec())
    }

    fn corrupt() -> &'static [u8] {
        b"\xde\xad\xbe\xef"
    }

    fn abc_only() -> DiffOptions {
        DiffOptions {
            kinds: [DiffKind::Abc].into(),
            ..Default::default()
        }
    }

    #[test]
    fn abc_only_raw_verdict_matches_container_and_full_modes() {
        let base = make_swf(vec![do_abc2(0, b"main", corrupt())]);
        let diff_flags = make_swf(vec![do_abc2(1, b"main", corrupt())]);
        let diff_name = make_swf(vec![do_abc2(0, b"other", corrupt())]);
        let diff_kind = make_swf(vec![do_abc(corrupt())]);

        for opts in [abc_only(), DiffOptions::default()] {
            let rep = diff_swfs(&base, &diff_flags, &opts).unwrap();
            assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
            assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(true), "flags: {rep:#?}");
            assert_eq!(rep.incomplete[0].location, "[0]", "{rep:#?}");

            let rep = diff_swfs(&base, &diff_name, &opts).unwrap();
            assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
            assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(true), "name: {rep:#?}");

            let rep = diff_swfs(&base, &diff_kind, &opts).unwrap();
            assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
            assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(true), "kind: {rep:#?}");

            // Unchanged corrupt container: raw bytes did not change, so nothing changed.
            let rep = diff_swfs(&base, &base, &opts).unwrap();
            assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
            assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(false), "{rep:#?}");
            assert!(!rep.has_differences(), "{rep:#?}");
        }
    }

    #[test]
    fn truncated_doabc2_header_keeps_raw_evidence_without_lenient_name_fallback() {
        // Flags word followed by a name that runs to EOF (no NUL terminator). `tag_abc`
        // would return this name leniently; the diff path must not fabricate one.
        let mut truncated_a = 0u32.to_le_bytes().to_vec();
        truncated_a.extend_from_slice(b"unterminated-name");
        let mut truncated_b = 0u32.to_le_bytes().to_vec();
        truncated_b.extend_from_slice(b"unterminated-other");
        let old = make_swf(vec![Tag::new(code::DO_ABC2, truncated_a)]);
        let new = make_swf(vec![Tag::new(code::DO_ABC2, truncated_b)]);

        for opts in [abc_only(), DiffOptions::default()] {
            let rep = diff_swfs(&old, &new, &opts).unwrap();
            assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
            assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(true), "{rep:#?}");
            assert_eq!(rep.incomplete[0].location, "[0]", "{rep:#?}");

            let same = diff_swfs(&old, &old, &opts).unwrap();
            assert_eq!(same.incomplete.len(), 1, "{same:#?}");
            assert_eq!(same.incomplete[0].raw_bytes_differ, Some(false), "{same:#?}");
            assert!(!same.has_differences(), "{same:#?}");
        }

        // A corrupted header must not borrow the lenient name to pair with a valid named tag.
        let mut abc = Vec::new();
        abc.extend_from_slice(&16u16.to_le_bytes());
        abc.extend_from_slice(&46u16.to_le_bytes());
        abc.extend_from_slice(&[1, 1, 1, 0, 0, 0, 0, 0, 0, 0]);
        let mut valid_body = 0u32.to_le_bytes().to_vec();
        valid_body.extend_from_slice(b"unterminated-name"); // no NUL: still truncated
        valid_body.push(0);
        valid_body.extend_from_slice(&abc);
        let valid = make_swf(vec![Tag::new(code::DO_ABC2, valid_body)]);
        let rep = diff_swfs(&old, &valid, &abc_only()).unwrap();
        assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
        assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(true), "{rep:#?}");
        // The truncated old container must not borrow the valid tag's name: it stays at its
        // path-only location while the valid named container is attributed by its own name.
        assert!(
            rep.abc.iter().any(|a| a.location == "[0]"),
            "truncated tag has no fabricated name: {rep:#?}"
        );
        assert!(
            rep.abc.iter().any(|a| a.location == "unterminated-name"),
            "valid named tag keeps its name: {rep:#?}"
        );
    }

    #[test]
    fn incomplete_raw_verdict_distinguishes_retained_tag_header_metadata() {
        // A parsed ABC retained with only its tag header metadata changed (long vs short header,
        // or a declared length/error) is incomplete while its body bytes stay identical.
        let mut abc = Vec::new();
        abc.extend_from_slice(&16u16.to_le_bytes()); // minor
        abc.extend_from_slice(&46u16.to_le_bytes()); // major
        abc.extend_from_slice(&[1, 1]); // int pool count 1, uint pool count 1
        abc.push(2); // double pool count 2
        abc.extend_from_slice(&[0; 8]); // one double entry
        abc.extend_from_slice(&[1, 1, 1, 1]); // string, namespace, ns_set, multiname counts
        abc.extend_from_slice(&[1, 0, 0, 0, 0]); // one method, no params
        abc.extend_from_slice(&[0, 0, 0, 0]); // metadata, instance, script, body counts
        let mut base = make_swf(vec![do_abc2(0, b"main", &abc)]);
        // Mark the retained tag as declared longer than its body so it enters the incomplete
        // path while its ABC payload itself still parses.
        base.timeline.tags[0].declared_len = Some(base.timeline.tags[0].body.len() as u32 + 1);
        base.timeline.tags[0].error = Some("tag truncated: declared body + 1 bytes".into());
        let base_len = base.timeline.tags[0].declared_len.unwrap();

        let mut long_header = base.clone();
        long_header.timeline.tags[0].long_header = true;

        let mut other_len = base.clone();
        other_len.timeline.tags[0].declared_len = Some(base_len + 1);

        for opts in [abc_only(), DiffOptions::default()] {
            // Same valid body and metadata: no difference and raw verdict stays identical.
            let same = diff_swfs(&base, &base, &opts).unwrap();
            assert_eq!(same.incomplete.len(), 1, "{same:#?}");
            assert_eq!(same.incomplete[0].raw_bytes_differ, Some(false), "{same:#?}");
            assert!(!same.has_differences(), "{same:#?}");

            for changed in [&long_header, &other_len] {
                let rep = diff_swfs(&base, changed, &opts).unwrap();
                assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
                assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(true), "{rep:#?}");
                assert!(rep.has_differences(), "{rep:#?}");
            }
        }
    }

    fn minimal_valid_abc(marker: u8) -> Vec<u8> {
        let mut abc = Vec::new();
        abc.extend_from_slice(&16u16.to_le_bytes());
        abc.extend_from_slice(&46u16.to_le_bytes());
        abc.extend_from_slice(&[2, marker, 1, 1, 1, 1, 1, 1]); // 1 int entry = marker; empty pools
        abc.extend_from_slice(&[0, 0, 0, 0, 0]); // methods, metadata, instances, scripts, bodies
        abc
    }

    fn make_raw_swf(tags: Vec<Tag>) -> Swf {
        let mut all = tags;
        all.push(Tag::new(code::END, vec![]));
        let swf = Swf::new(
            10,
            Rect {
                x_min: 0,
                x_max: 16000,
                y_min: 0,
                y_max: 12000,
            },
            24.0,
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

    #[test]
    fn swapped_named_and_unnamed_doabc_containers_report_order_change() {
        let a = minimal_valid_abc(1);
        let b = minimal_valid_abc(2);

        // Named DoABC2 tags swapped.
        let old_named = make_swf(vec![do_abc2(0, b"first", &a), do_abc2(0, b"second", &b)]);
        let new_named = make_swf(vec![do_abc2(0, b"second", &b), do_abc2(0, b"first", &a)]);
        for (l, r) in [(&old_named, &new_named), (&new_named, &old_named)] {
            let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
            assert!(rep.has_differences(), "named swap must differ: {rep:#?}");
            assert_eq!(rep.abc.len(), 2, "both swapped containers reported: {rep:#?}");
        }

        // Unnamed DoABC tags swapped.
        let old_unnamed = make_swf(vec![do_abc(&a), do_abc(&b)]);
        let new_unnamed = make_swf(vec![do_abc(&b), do_abc(&a)]);
        for (l, r) in [(&old_unnamed, &new_unnamed), (&new_unnamed, &old_unnamed)] {
            let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
            assert!(rep.has_differences(), "unnamed swap must differ: {rep:#?}");
            assert_eq!(rep.abc.len(), 2, "both swapped unnamed containers reported: {rep:#?}");
        }

        // Front insertion preserves relative order of existing containers (no false order diff).
        let c = minimal_valid_abc(3);
        let inserted = make_swf(vec![
            do_abc2(0, b"zero", &c),
            do_abc2(0, b"first", &a),
            do_abc2(0, b"second", &b),
        ]);
        let rep = diff_swfs(&old_named, &inserted, &abc_only()).unwrap();
        assert_eq!(rep.abc.len(), 1, "only newly inserted container reported: {rep:#?}");
        assert_eq!(rep.abc[0].location, "zero");
    }

    #[test]
    fn doabc_moved_past_last_show_frame_reports_placement_change() {
        let a = minimal_valid_abc(1);
        let before = make_raw_swf(vec![
            do_abc2(0, b"main", &a),
            Tag::new(code::SHOW_FRAME, vec![]),
        ]);
        let after = make_raw_swf(vec![
            Tag::new(code::SHOW_FRAME, vec![]),
            do_abc2(0, b"main", &a),
        ]);
        for (l, r) in [(&before, &after), (&after, &before)] {
            let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
            assert!(rep.has_differences(), "move across ShowFrame must differ: {rep:#?}");
            assert_eq!(rep.abc.len(), 1, "{rep:#?}");
        }

        // Inserting an unrelated tag in the same frame does not perturb ABC placement.
        let with_bg = make_raw_swf(vec![
            Tag::new(code::SET_BACKGROUND_COLOR, vec![0, 0, 0]),
            do_abc2(0, b"main", &a),
            Tag::new(code::SHOW_FRAME, vec![]),
        ]);
        let rep = diff_swfs(&before, &with_bg, &abc_only()).unwrap();
        assert!(!rep.has_differences(), "same-frame unrelated tag must not perturb abc: {rep:#?}");
    }
}
