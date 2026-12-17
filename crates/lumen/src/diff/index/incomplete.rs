//! Pairing for ABC containers that could not be indexed.
//!
//! A container whose ABC failed to parse (or whose pack enumeration was blocked) still has
//! exact bytes, so it can be paired and reported as incomplete instead of reading as
//! unchanged. Pairing prefers an exact `(hash, location)` match, then an exact hash, then the
//! DoABC2 name, and finally the container's ordinal, so identical corrupt entries stay
//! aligned and only genuinely unmatched ones are reported on their own side.

use crate::export::inspection::{AbcView, InputView};
use crate::diff::ScriptIncomplete;
use crate::tags::Tag;
use super::scripts::As3PairIndex;

/// Raw-container evidence for an incomplete tag: everything the reader retained about the
/// original tag bytes, not just its body. Two truncated tags with the same body bytes but a
/// different long/short header encoding, declared length, or truncation flag are distinct raw
/// inputs, so `raw_bytes_differ` must see them as different.
pub(crate) fn raw_tag_digest(tag: &Tag) -> [u8; 32] {
    let mut bytes = Vec::with_capacity(20 + tag.body.len());
    bytes.extend_from_slice(&tag.code.to_le_bytes());
    bytes.push(u8::from(tag.long_header));
    match tag.declared_len {
        Some(len) => {
            bytes.push(1);
            bytes.extend_from_slice(&len.to_le_bytes());
        }
        None => bytes.push(0),
    }
    // `Tag::error` is diagnostic text derived from the declared length, not a filesystem
    // path; carry its presence (the declared length above is the authoritative value) so
    // wording/path changes in diagnostics cannot make identical bytes hash differently.
    bytes.push(u8::from(tag.error.is_some()));
    bytes.extend_from_slice(&(tag.body.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&tag.body);
    crate::digest::content(&bytes)
}

pub(in crate::diff) struct IncompleteAbc {
    location: String,
    doabc2_name: Option<String>,
    raw_hash: [u8; 32],
    reason: String,
}

pub(in crate::diff) fn incomplete_abc_list(inventory: &InputView<'_>) -> Vec<IncompleteAbc> {
    let mut out = Vec::new();
    for view in inventory.abcs() {
        if let Some(reason) = parse_or_block_reason(&view) {
            // Hash the complete tag forensics (tag kind, header encoding, declared length,
            // truncation error, and raw body) so differing containers never report `raw bytes
            // identical`.
            let raw_hash = inventory
                .swf()
                .tag(view.tag_path())
                .map(raw_tag_digest)
                .unwrap_or_else(|| {
                    let raw_tag = view.raw_tag();
                    let mut raw_bytes = Vec::with_capacity(2 + raw_tag.len());
                    raw_bytes.extend_from_slice(&view.tag_code().to_le_bytes());
                    raw_bytes.extend_from_slice(raw_tag);
                    crate::digest::content(&raw_bytes)
                });
            let location = format!(
                "[{}]",
                view.tag_path()
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join("/")
            );
            let doabc2_name = view.name().filter(|n| !n.is_empty()).map(str::to_owned);
            out.push(IncompleteAbc {
                location,
                doabc2_name,
                raw_hash,
                reason,
            });
        }
    }
    out
}

/// Why this ABC's scripts cannot be compared, or `None` when its packs indexed normally.
pub(in crate::diff) fn parse_or_block_reason(view: &AbcView<'_>) -> Option<String> {
    if let Some(e) = view.parse_error() {
        return Some(format!("ABC failed to parse: {e}"));
    }
    if view.enumeration_blocked() {
        return Some("pack enumeration blocked: a class trait points outside its pool".into());
    }
    if view.abc().is_none() || !view.absence_trustworthy() {
        return Some("ABC coverage is incomplete because the tag or its references are damaged".into());
    }
    None
}

/// One pairing pass over both sides in location order. Equal-order matching makes duplicate
/// corrupt payloads independent of either side's traversal order.
fn pair_pass(
    old_side: &[IncompleteAbc],
    new_side: &[IncompleteAbc],
    used_old: &mut [bool],
    used_new: &mut [bool],
    pairs: &mut Vec<(Option<usize>, Option<usize>)>,
    matches: impl Fn(&IncompleteAbc, &IncompleteAbc) -> bool,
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

pub(in crate::diff) fn pair_incomplete_list(
    old_side: &[IncompleteAbc],
    new_side: &[IncompleteAbc],
    report: &mut super::DiffReport,
) {
    let mut used_old = vec![false; old_side.len()];
    let mut used_new = vec![false; new_side.len()];
    let mut pairs: Vec<(Option<usize>, Option<usize>)> = Vec::new();

    // Five passes, most specific first, so identical corrupt entries align symmetrically:
    // exact (hash, location), exact hash, exact (name, location), exact name, exact location.
    pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        a.raw_hash == b.raw_hash && b.location == a.location
    });
    pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        a.raw_hash == b.raw_hash
    });
    pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        a.doabc2_name.is_some() && b.doabc2_name == a.doabc2_name && b.location == a.location
    });
    pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        a.doabc2_name.is_some() && b.doabc2_name == a.doabc2_name
    });
    pair_pass(old_side, new_side, &mut used_old, &mut used_new, &mut pairs, |a, b| {
        b.location == a.location
    });

    // Remaining unpaired entries.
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

/// Fills `report.incomplete` with uncomparable ABC scripts and untraversable deep sprites.
pub(in crate::diff) fn record_incomplete_scripts(
    index: &As3PairIndex<'_>,
    report: &mut super::DiffReport,
) {
    let old_abcs = incomplete_abc_list(&index.old_inventory);
    let new_abcs = incomplete_abc_list(&index.new_inventory);
    pair_incomplete_list(&old_abcs, &new_abcs, report);

    let to_sprite_incomplete = |inv: &InputView<'_>| -> Vec<IncompleteAbc> {
        inv.untraversable_sprites()
            .iter()
            .map(|(path, hash)| IncompleteAbc {
                location: format!(
                    "[{}]",
                    path.iter().map(usize::to_string).collect::<Vec<_>>().join("/")
                ),
                doabc2_name: None,
                raw_hash: inv
                    .swf()
                    .tag(path)
                    .map(raw_tag_digest)
                    .unwrap_or(*hash),
                reason: "DefineSprite could not be traversed (nesting depth limit or truncated header)".into(),
            })
            .collect()
    };
    let old_sprites = to_sprite_incomplete(&index.old_inventory);
    let new_sprites = to_sprite_incomplete(&index.new_inventory);
    if !old_sprites.is_empty() || !new_sprites.is_empty() {
        pair_incomplete_list(&old_sprites, &new_sprites, report);
    }

    report
        .incomplete
        .sort_by(|a, b| (&a.location, &a.side, &a.reason).cmp(&(&b.location, &b.side, &b.reason)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::DiffReport;
    use crate::export::inspection::{InputId, InputView};
    use crate::tags::{code, Tag};
    use crate::Swf;

    fn swf_with(tags: Vec<Tag>) -> Swf {
        Swf::new(10, Default::default(), 24.0, 1, tags)
    }

    fn doabc2_tag(flags: u32, name: &str, abc_payload: &[u8]) -> Tag {
        let mut body = Vec::new();
        body.extend_from_slice(&flags.to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(abc_payload);
        Tag::new(code::DO_ABC2, body)
    }

    fn compare_incomplete(old: &Swf, new: &Swf) -> DiffReport {
        let (old_inv, new_inv, _) = InputView::collect_pair(InputId(0), old, InputId(1), new, false);
        let old_list = incomplete_abc_list(&old_inv);
        let new_list = incomplete_abc_list(&new_inv);
        let mut report = DiffReport::default();
        pair_incomplete_list(&old_list, &new_list, &mut report);
        report
    }

    #[test]
    fn incomplete_raw_hash_distinguishes_doabc2_flags_name_and_tag_kind() {
        let corrupt = b"\x10\x00\x2e\x00\xff\xff";

        // Same corrupt payload, identical DoABC2 container -> raw_bytes_differ == Some(false).
        let base = swf_with(vec![doabc2_tag(0, "main", corrupt)]);
        let same = compare_incomplete(&base, &base);
        assert_eq!(same.incomplete.len(), 1, "{same:#?}");
        assert_eq!(same.incomplete[0].raw_bytes_differ, Some(false));

        // Different DoABC2 flags -> raw_bytes_differ == Some(true).
        let diff_flags = swf_with(vec![doabc2_tag(1, "main", corrupt)]);
        let rep = compare_incomplete(&base, &diff_flags);
        assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
        assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(true));

        // Different DoABC2 name -> raw_bytes_differ == Some(true).
        let diff_name = swf_with(vec![doabc2_tag(0, "other", corrupt)]);
        let rep = compare_incomplete(&base, &diff_name);
        assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
        assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(true));

        // Different tag kind (DO_ABC vs DO_ABC2) with identical corrupt payload -> Some(true).
        let do_abc = swf_with(vec![Tag::new(code::DO_ABC, corrupt.to_vec())]);
        let rep = compare_incomplete(&base, &do_abc);
        assert_eq!(rep.incomplete.len(), 1, "{rep:#?}");
        assert_eq!(rep.incomplete[0].raw_bytes_differ, Some(true));
    }

    #[test]
    fn incomplete_raw_hash_includes_header_encoding_declared_len_error_and_body() {
        let corrupt = b"\x10\x00\x2e\x00\xff\xff";
        let base_tag = || doabc2_tag(0, "main", corrupt);
        let base_hash = raw_tag_digest(&base_tag());

        // Truncation: declared length and error differ while the retained body is identical.
        let mut truncated = base_tag();
        truncated.long_header = true;
        truncated.declared_len = Some(999);
        truncated.error = Some("tag truncated: declared 999 bytes".into());
        assert_ne!(raw_tag_digest(&truncated), base_hash);

        // Different declared length alone changes the forensic digest.
        let mut other_len = truncated.clone();
        other_len.declared_len = Some(1000);
        other_len.error = Some("tag truncated: declared 1000 bytes".into());
        assert_ne!(raw_tag_digest(&other_len), raw_tag_digest(&truncated));

        // Different header encoding (short vs long) changes the forensic digest.
        let mut long_header = base_tag();
        long_header.long_header = true;
        assert_ne!(raw_tag_digest(&long_header), base_hash);

        // Diagnostic wording is not part of the byte identity: same tag data with a
        // different error message (for example one carrying a host path) hashes identically.
        let mut other_error = truncated.clone();
        other_error.error = Some("different diagnostic /tmp/path".into());
        assert_eq!(raw_tag_digest(&other_error), raw_tag_digest(&truncated));

        // Body bytes participate.
        let mut other_body = base_tag();
        other_body.body.push(0xaa);
        assert_ne!(raw_tag_digest(&other_body), base_hash);
    }
}
