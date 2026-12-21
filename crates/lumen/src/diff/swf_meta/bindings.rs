//! Diffing of the symbol bindings the SymbolClass and ExportAssets tags attach to characters.
//!
//! The `id: name` entries are read through [`crate::diff::tag_meta`]; everything here is pairing
//! policy: which id moved with which asset, and what counts as a semantic edit.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::export::Kind;
use crate::io::Reader;
use crate::tags::code;
use crate::Swf;

use super::super::index::{CanonicalId, IdMap, Side};
use super::super::util::{hash_hex, hex_bytes, matches_filter};
use super::super::{BindingChange, BindingDiff, BindingKind, DiffOptions, DiffReport};

/// One binding target as a side stores it, plus everything the pairing and the asset index
/// resolved it to.
#[derive(Clone, Copy)]
struct BindingTarget {
    raw: u16,
    canonical: Option<CanonicalId>,
    kind: Option<Kind>,
}

impl BindingTarget {
    fn side(ids: Vec<u16>, side: Side, id_map: &IdMap) -> Vec<Self> {
        ids.into_iter()
            .map(|raw| Self {
                raw,
                canonical: id_map.get(side, raw),
                kind: id_map.binding_kind(side, raw),
            })
            .collect()
    }

    fn label(self) -> String {
        format!("id:{}", self.raw)
    }

    /// The label for a rebind at an unchanged raw id. Both sides would otherwise print the same
    /// `id:{raw}`, so the identity that changed has to be named. The asset kind is the readable
    /// discriminator when it differs; otherwise the canonical ordinal is the only identity the
    /// pairing exposes, and an unresolved side says so instead of inventing one.
    fn rebind_label(self, other: Self) -> String {
        if let (Some(kind), Some(other_kind)) = (self.kind, other.kind) {
            if kind != other_kind {
                return format!("id:{} ({})", self.raw, kind.dir());
            }
        }
        match self.canonical {
            Some(canonical) => format!("id:{} (asset #{})", self.raw, canonical.0),
            None => match (self.kind, other.kind) {
                (Some(kind), None) if other.canonical.is_none() => {
                    format!("id:{} ({})", self.raw, kind.dir())
                }
                _ => format!("id:{} (unresolved)", self.raw),
            },
        }
    }
}

/// Records one binding change and keeps the summary counter in step with it, so no branch can
/// push a diff without counting it.
fn record_binding(report: &mut DiffReport, kind: BindingKind, name: &str, change: BindingChange) {
    match change {
        BindingChange::Added { .. } => report.summary.added += 1,
        BindingChange::Removed { .. } => report.summary.removed += 1,
        BindingChange::Modified { .. } => report.summary.modified += 1,
    }
    report.bindings.push(BindingDiff { kind, name: name.to_string(), change });
}

/// The document class is a single root binding: it is either present or absent, and an empty
/// id list on both sides is not a change.
fn diff_document_class(
    report: &mut DiffReport,
    kind: BindingKind,
    name: &str,
    old_empty: bool,
    new_empty: bool,
) {
    match (old_empty, new_empty) {
        (false, false) | (true, true) => {}
        (true, false) => record_binding(report, kind, name, BindingChange::Added { target: "root".into() }),
        (false, true) => record_binding(report, kind, name, BindingChange::Removed { target: "root".into() }),
    }
}

pub(super) fn diff(
    old: &Swf,
    new: &Swf,
    id_map: &IdMap,
    opts: &DiffOptions,
    report: &mut DiffReport,
) {
    let mut old_map = collect_bindings(old);
    let mut new_map = collect_bindings(new);
    let keys: BTreeSet<(BindingKind, String)> =
        old_map.keys().chain(new_map.keys()).cloned().collect();
    for key in keys {
        if !matches_filter(opts, &key.1) {
            continue;
        }
        let old_ids = old_map.remove(&key).unwrap_or_default();
        let new_ids = new_map.remove(&key).unwrap_or_default();
        let (kind, name) = key;
        if kind == BindingKind::DocumentClass {
            diff_document_class(report, kind, &name, old_ids.is_empty(), new_ids.is_empty());
        } else {
            diff_binding_targets(report, kind, &name, old_ids, new_ids, id_map, opts);
        }
    }
}

/// Match by paired asset before considering raw ids. Otherwise a reused id can consume
/// the target of a pure renumbering in a multi-target binding.
fn diff_binding_targets(
    report: &mut DiffReport,
    kind: BindingKind,
    name: &str,
    old_ids: Vec<u16>,
    new_ids: Vec<u16>,
    id_map: &IdMap,
    opts: &DiffOptions,
) {
    let mut new_targets = VecDeque::from(BindingTarget::side(new_ids, Side::New, id_map));

    let mut old_left = BindingTarget::side(old_ids, Side::Old, id_map);
    old_left.retain(|old| {
        let Some(canonical) = old.canonical else { return true };
        let Some(pos) = new_targets.iter().position(|new| new.canonical == Some(canonical)) else {
            return true;
        };
        let new = new_targets.remove(pos).expect("matched asset");
        if old.raw != new.raw {
            if opts.show_non_semantic {
                record_binding(report, kind, name, BindingChange::Modified {
                    old_target: old.label(),
                    new_target: new.label(),
                });
            } else {
                report.summary.non_semantic_suppressed += 1;
            }
        }
        false
    });

    // Keep dangling references quiet. A real replacement needs distinct labels even
    // when both files use the very same character id.
    old_left.retain(|old| {
        let Some(pos) = new_targets.iter().position(|new| new.raw == old.raw) else {
            return true;
        };
        let new = new_targets.remove(pos).expect("matched id");
        if canonical_identity_confirmed_different(*old, new) {
            record_binding(report, kind, name, BindingChange::Modified {
                old_target: old.rebind_label(new),
                new_target: new.rebind_label(*old),
            });
        }
        false
    });

    let mut old_left = VecDeque::from(old_left);
    while !old_left.is_empty() && !new_targets.is_empty() {
        let old_target = old_left.pop_front().expect("checked non-empty");
        let new_target = new_targets.pop_front().expect("checked non-empty");
        record_binding(
            report,
            kind,
            name,
            BindingChange::Modified {
                old_target: old_target.label(),
                new_target: new_target.label(),
            },
        );
    }
    for old_target in old_left {
        record_binding(report, kind, name, BindingChange::Removed { target: old_target.label() });
    }
    for new_target in new_targets {
        record_binding(report, kind, name, BindingChange::Added { target: new_target.label() });
    }
}

/// Whether two targets at the same raw id are provably different assets.
///
/// Both resolvable canonicals that differ are proof. A resolved target on one side paired
/// against a different or dangling target on the other side is also proof: either its
/// canonical partner moved to another raw id (leaving this raw id dangling or pointing at a
/// different asset), or a local definition appeared/disappeared while the binding kept the
/// same raw id. Two unpaired definitions prove a rebind when their asset kinds differ; two
/// mutually dangling references (`None` on both sides) stay quiet.
fn canonical_identity_confirmed_different(old: BindingTarget, new: BindingTarget) -> bool {
    match (old.canonical, new.canonical) {
        (Some(old), Some(new)) => old != new,
        (Some(_), None) | (None, Some(_)) => true,
        (None, None) => match (old.kind, new.kind) {
            (Some(old), Some(new)) => old != new,
            (Some(_), None) | (None, Some(_)) => true,
            (None, None) => false,
        },
    }
}

fn read_binding_name(r: &mut Reader) -> crate::Result<String> {
    let mut raw_bytes = Vec::new();
    let mut terminated = false;
    while !r.is_empty() {
        let b = r.u8()?;
        if b == 0 {
            terminated = true;
            break;
        }
        raw_bytes.push(b);
    }
    let mut name = match std::str::from_utf8(&raw_bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => format!(
            "{} [raw:{}]",
            String::from_utf8_lossy(&raw_bytes),
            hash_hex(&raw_bytes)
        ),
    };
    if !terminated {
        name.push_str(" [unterminated]");
    }
    // A NUL cannot appear in a decoded C string, so a malformed name can never collide with a
    // literal valid binding name that happens to spell the same annotation suffix.
    if !terminated || std::str::from_utf8(&raw_bytes).is_err() {
        name.insert(0, '\0');
    }
    Ok(name)
}

/// Records a malformed-list marker under the tag's binding kind, so missing NULs, truncation,
/// and trailing bytes cannot collapse into an otherwise equal valid record.
fn push_structural_marker(
    map: &mut BTreeMap<(BindingKind, String), Vec<u16>>,
    kind: BindingKind,
    marker: String,
) {
    let marker = format!("\0{marker}");
    let ids = map.entry((kind, marker)).or_default();
    if !ids.contains(&0) {
        ids.push(0);
    }
}

fn collect_bindings(swf: &Swf) -> BTreeMap<(BindingKind, String), Vec<u16>> {
    let mut map: BTreeMap<(BindingKind, String), Vec<u16>> = BTreeMap::new();
    swf.walk(|_, tag| {
        if tag.code != code::SYMBOL_CLASS && tag.code != code::EXPORT_ASSETS {
            return;
        }
        let marker_kind = if tag.code == code::EXPORT_ASSETS {
            BindingKind::ExportAsset
        } else {
            BindingKind::SymbolClass
        };
        let mut r = Reader::new(&tag.body);
        let Ok(count) = r.u16() else {
            push_structural_marker(
                &mut map,
                marker_kind,
                format!("<truncated:{}>", hex_bytes(&tag.body)),
            );
            return;
        };
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let Ok(id) = r.u16() else {
                push_structural_marker(
                    &mut map,
                    marker_kind,
                    format!("<truncated:{}>", hex_bytes(&tag.body)),
                );
                return;
            };
            let Ok(name) = read_binding_name(&mut r) else {
                push_structural_marker(
                    &mut map,
                    marker_kind,
                    format!("<truncated:{}>", hex_bytes(&tag.body)),
                );
                return;
            };
            entries.push((id, name));
        }
        let trailing = r.rest();
        if !trailing.is_empty() {
            push_structural_marker(
                &mut map,
                marker_kind,
                format!(
                    "<trailing:{} bytes blake3 {}>",
                    trailing.len(),
                    hash_hex(trailing)
                ),
            );
        }
        for (id, name) in entries {
            let kind = if tag.code == code::EXPORT_ASSETS {
                BindingKind::ExportAsset
            } else if id == 0 {
                BindingKind::DocumentClass
            } else {
                BindingKind::SymbolClass
            };
            let ids = map.entry((kind, name)).or_default();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    });
    for ids in map.values_mut() {
        ids.sort_unstable();
    }
    map
}

#[cfg(test)]
mod tests {
    use crate::diff::{diff_swfs, BindingChange, DiffKind, DiffOptions};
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

    fn id_name_tag(code: u16, entries: &[(u16, &[u8])], trailing: &[u8]) -> Tag {
        let mut body = (entries.len() as u16).to_le_bytes().to_vec();
        for (id, name) in entries {
            body.extend(id.to_le_bytes());
            body.extend_from_slice(name);
        }
        body.extend_from_slice(trailing);
        Tag::new(code, body)
    }

    fn bindings_only() -> DiffOptions {
        DiffOptions {
            kinds: [DiffKind::Bindings].into(),
            ..Default::default()
        }
    }

    #[test]
    fn missing_nul_and_trailing_bytes_are_distinguished_from_valid_bindings() {
        for code in [code::SYMBOL_CLASS, code::EXPORT_ASSETS] {
            let valid = make_swf(vec![id_name_tag(code, &[(7, b"assets.Item\0")], &[])]);
            // The same decoded name but no NUL terminator: it must not look identical.
            let unterminated = make_swf(vec![id_name_tag(code, &[(7, b"assets.Item")], &[])]);
            let report = diff_swfs(&valid, &unterminated, &bindings_only()).unwrap();
            assert!(report.has_differences(), "{report:#?}");

            // Random bytes after a valid record must surface as a structural difference.
            let trailing = make_swf(vec![id_name_tag(code, &[(7, b"assets.Item\0")], &[0xde, 0xad])]);
            let report = diff_swfs(&valid, &trailing, &bindings_only()).unwrap();
            assert!(report.has_differences(), "{report:#?}");

            // Distinct trailing byte sequences must not collapse to one marker.
            let trailing_a = make_swf(vec![id_name_tag(code, &[(7, b"assets.Item\0")], &[0xaa])]);
            let trailing_b = make_swf(vec![id_name_tag(code, &[(7, b"assets.Item\0")], &[0xbb])]);
            let report = diff_swfs(&trailing_a, &trailing_b, &bindings_only()).unwrap();
            assert!(report.has_differences(), "{report:#?}");

            // A truncated trailing id/name is a difference, not a silent valid list.
            let truncated = make_swf(vec![id_name_tag(code, &[(7, b"assets.Item\0")], &[1])]);
            let report = diff_swfs(&valid, &truncated, &bindings_only()).unwrap();
            assert!(report.has_differences(), "{report:#?}");
        }
    }

    #[test]
    fn valid_c_strings_containing_separators_and_annotation_like_text_are_preserved() {
        // Names containing ';', backslash, and the literal annotation spelling used for
        // malformed entries must round-trip as ordinary bindings without being folded.
        let name = br#"A; frame 2: B [unterminated] [raw:abc]"#;
        let mut valid_name = name.to_vec();
        valid_name.push(0);

        for chain in [code::SYMBOL_CLASS, code::EXPORT_ASSETS] {
            let old = make_swf(vec![id_name_tag(chain, &[(7, &valid_name)], &[])]);
            // Identical bytes stay silent.
            let same = diff_swfs(&old, &old, &bindings_only()).unwrap();
            assert!(!same.has_differences(), "{same:#?}");
            let binding = same.bindings.first();
            assert!(binding.is_none(), "{same:#?}");

            // A different valid name carrying the same suspicious suffix must still differ and
            // report the exact unmodified literal name.
            let other = make_swf(vec![id_name_tag(chain, &[(7, b"other\0")], &[])]);
            let report = diff_swfs(&old, &other, &bindings_only()).unwrap();
            let removed = report
                .bindings
                .iter()
                .find(|b| matches!(b.change, BindingChange::Removed { .. }))
                .unwrap_or_else(|| panic!("{report:#?}"));
            assert_eq!(removed.name.as_bytes(), name, "{report:#?}");
        }

        // A malformed unterminated name must not collapse onto a valid name that literally
        // spells the same annotation suffix.
        let malformed = make_swf(vec![id_name_tag(code::SYMBOL_CLASS, &[(7, name)], &[])]);
        let report = diff_swfs(&valid_name_swf(), &malformed, &bindings_only()).unwrap();
        assert!(report.has_differences(), "{report:#?}");
    }

    fn valid_name_swf() -> Swf {
        let name = br#"A; frame 2: B [unterminated] [raw:abc]"#;
        let mut terminated = name.to_vec();
        terminated.push(0);
        make_swf(vec![id_name_tag(code::SYMBOL_CLASS, &[(7, &terminated)], &[])])
    }
}
