//! Asset report emission: turns pairing outcomes into `AssetDiff` records.
//!
//! Filtering, final normalization, text/image decoding and summary accounting all happen
//! here; pairing itself lives in [`super::pair`].

use std::cell::OnceCell;

use crate::diff::line_diff::diff_lines;
use crate::diff::util::{diff_field_maps, matches_filter};
use crate::export::Kind;
use crate::render::Renderer;
use crate::tags::{code, Tag};
use crate::Swf;

use super::pair::{base_key, normalize_entry, Outcome, Paired};
use super::{
    includes, AssetChange, AssetDiff, AssetEntry, DiffKind, DiffOptions, DiffReport, IdMap, Side,
};

pub(super) fn emit_assets<'a>(
    paired: Vec<Paired<'a>>,
    old_swf: &'a Swf,
    new_swf: &'a Swf,
    id_map: &IdMap,
    opts: &DiffOptions,
    report: &mut DiffReport,
) {
    let old_renderer = OnceCell::new();
    let new_renderer = OnceCell::new();
    let old_version = old_swf.header.version;
    let new_version = new_swf.header.version;
    let isolated_companions = old_swf.has_iggy_companions() || new_swf.has_iggy_companions();

    for Paired { key, outcome } in paired {
        let entry = outcome.report_entry();
        let kind = entry.kind;
        if !includes(opts, DiffKind::Export(kind)) {
            continue;
        }
        if opts.filter.is_some()
            && !matches_filter(opts, &key)
            && !matches_filter(opts, &base_key(entry))
        {
            match &outcome {
                Outcome::Pair(old, _) if matches_filter(opts, &base_key(old)) => {}
                _ => continue,
            }
        }
        match outcome {
            Outcome::Pair(mut old, mut new) => {
                // Buttons can reference sprites paired in the final stage.
                if old.kind == Kind::Buttons {
                    normalize_entry(&mut old, old_version, Side::Old, id_map);
                    normalize_entry(&mut new, new_version, Side::New, id_map);
                }
                compare_pair(
                    &old,
                    &new,
                    key,
                    id_map,
                    isolated_companions,
                    opts,
                    old_swf,
                    new_swf,
                    &old_renderer,
                    &new_renderer,
                    report,
                );
            }
            Outcome::Removed(mut old) => {
                if old.kind == Kind::Buttons {
                    normalize_entry(&mut old, old_version, Side::Old, id_map);
                }
                record_removed(&old, key, report);
            }
            Outcome::Added(mut new) => {
                if new.kind == Kind::Buttons {
                    normalize_entry(&mut new, new_version, Side::New, id_map);
                }
                record_added(&new, key, report);
            }
        }
    }
}

fn lazy_text_lines<'a>(
    entry: &AssetEntry<'a>,
    side: &str,
    swf: &'a Swf,
    cell: &OnceCell<Renderer<'a>>,
    warnings: &mut Vec<String>,
) -> Option<Vec<String>> {
    if !matches!(
        entry.tag.code,
        code::DEFINE_TEXT | code::DEFINE_TEXT2 | code::DEFINE_EDIT_TEXT
    ) {
        return None;
    }
    let lines = if entry.tag.code == code::DEFINE_EDIT_TEXT {
        crate::diff::tag_meta::edit_text(entry.tag).map(|text| text.lines().map(str::to_owned).collect())
    } else {
        text_lines(entry.tag, cell.get_or_init(|| Renderer::new(swf)))
    };
    match lines {
        Ok(lines) => Some(lines),
        Err(error) => {
            let path = entry
                .path
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(".");
            warnings.push(format!(
                "{side} {path} {}: text unavailable: {error}",
                entry.tag.name()
            ));
            None
        }
    }
}

fn text_lines(tag: &Tag, renderer: &Renderer<'_>) -> crate::Result<Vec<String>> {
    let records = crate::export::text::records(tag, renderer.fonts())?;
    Ok(records
        .into_iter()
        .flat_map(|record| record.lines().map(str::to_owned).collect::<Vec<_>>())
        .collect())
}

/// Emits `Modified`, `IdShifted`, or nothing for a paired asset.
#[allow(clippy::too_many_arguments)]
fn compare_pair<'a>(
    old: &AssetEntry<'a>,
    new: &AssetEntry<'a>,
    key: String,
    id_map: &IdMap,
    isolated_companions: bool,
    opts: &DiffOptions,
    old_swf: &'a Swf,
    new_swf: &'a Swf,
    old_renderer: &OnceCell<Renderer<'a>>,
    new_renderer: &OnceCell<Renderer<'a>>,
    report: &mut DiffReport,
) {
    let kind = old.kind;
    if old.hash == new.hash {
        // A rename must be decided before the id check: an anonymous asset that gained a
        // symbol name keeps its character id, so `old.id == new.id` would swallow the change.
        if old.name != new.name {
            record_renamed(kind, old, new, key, report);
            return;
        }
        if old.id == new.id {
            return;
        }
        let (Some(old_id), Some(new_id)) = (old.id, new.id) else {
            return;
        };
        record_id_shifted(kind, old_id, new_id, &new.hash, key, opts, report);
        return;
    }
    let old_meta = super::metadata_fields(old.tag, &old.companions);
    let new_meta = super::metadata_fields(new.tag, &new.companions);
    let mut details = diff_field_maps(&old_meta, &new_meta);
    // Avoid leaking an already-normalized Font ID as a semantic field change when the text
    // content changed alongside a pure font renumbering to the same canonical font.
    if !opts.show_non_semantic {
        details.retain(|change| {
            if change.field != "Font ID" {
                return true;
            }
            let (Ok(old_ref), Ok(new_ref)) =
                (change.old.parse::<u16>(), change.new.parse::<u16>())
            else {
                return true;
            };
            !matches!(
                (id_map.get(Side::Old, old_ref), id_map.get(Side::New, new_ref)),
                (Some(a), Some(b)) if a == b
            )
        });
    }
    // Text decoding runs regardless of `include_hunks`, so verdict-only runs collect the
    // same decoding warnings as full runs; only the line diff and hunk retention are skipped.
    let old_text = lazy_text_lines(old, "old", old_swf, old_renderer, &mut report.warnings);
    let new_text = lazy_text_lines(new, "new", new_swf, new_renderer, &mut report.warnings);
    let text_hunks = if opts.include_hunks {
        match (&old_text, &new_text) {
            (Some(a), Some(b)) if a != b => diff_lines(a, b, opts.context_lines, None),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    // Decoding happens only here: the hashes differ, the asset is an image, and both sides
    // parsed. A format that cannot be decoded leaves the comparison out and warns instead
    // of failing the whole diff.
    let image = if kind == Kind::Images {
        let old_companion =
            crate::diff::image::companion_source(old_swf, old.tag, isolated_companions);
        let new_companion =
            crate::diff::image::companion_source(new_swf, new.tag, isolated_companions);
        match crate::diff::image::compare_images(
            old.tag,
            old.jpeg_tables,
            old_companion,
            new.tag,
            new.jpeg_tables,
            new_companion,
        ) {
            Ok(image) => Some(image),
            Err(error) => {
                report
                    .warnings
                    .push(format!("{key}: image pixels unavailable: {error}"));
                None
            }
        }
    } else {
        None
    };
    report.assets.push(AssetDiff {
        kind,
        key,
        change: AssetChange::Modified {
            old_id: old.id,
            new_id: new.id,
            old_hash: old.hash.clone(),
            new_hash: new.hash.clone(),
            old_bytes: old.bytes,
            new_bytes: new.bytes,
            details,
            text_hunks,
            image,
        },
    });
    report.summary.modified += 1;
}

fn record_id_shifted(
    kind: Kind,
    old_id: u16,
    new_id: u16,
    hash: &str,
    key: String,
    opts: &DiffOptions,
    report: &mut DiffReport,
) {
    if opts.show_non_semantic {
        report.assets.push(AssetDiff {
            kind,
            key,
            change: AssetChange::IdShifted {
                old_id,
                new_id,
                hash: hash.to_string(),
            },
        });
        report.summary.modified += 1;
    } else {
        report.summary.non_semantic_suppressed += 1;
    }
}

/// Emits one `Renamed` entry for a pair whose payload is byte identical but whose key moved.
/// Both keys are kept because `key` alone is the new side's: a reader has to see what the asset
/// used to be addressed by to recognise the rename.
fn record_renamed(
    kind: Kind,
    old: &AssetEntry<'_>,
    new: &AssetEntry<'_>,
    key: String,
    report: &mut DiffReport,
) {
    report.assets.push(AssetDiff {
        kind,
        key,
        change: AssetChange::Renamed {
            old_key: base_key(old),
            new_key: base_key(new),
            old_id: old.id,
            new_id: new.id,
            hash: new.hash.clone(),
            bytes: new.bytes,
        },
    });
    report.summary.renamed += 1;
}

fn record_removed(entry: &AssetEntry<'_>, key: String, report: &mut DiffReport) {
    report.assets.push(AssetDiff {
        kind: entry.kind,
        key,
        change: AssetChange::Removed {
            old_id: entry.id,
            old_hash: entry.hash.clone(),
            old_bytes: entry.bytes,
        },
    });
    report.summary.removed += 1;
}

fn record_added(entry: &AssetEntry<'_>, key: String, report: &mut DiffReport) {
    report.assets.push(AssetDiff {
        kind: entry.kind,
        key,
        change: AssetChange::Added {
            new_id: entry.id,
            new_hash: entry.hash.clone(),
            new_bytes: entry.bytes,
        },
    });
    report.summary.added += 1;
}

#[cfg(test)]
mod tests {
    use crate::diff::{diff_swfs, AssetChange, DiffOptions, DiffReport, TextHunk};
    use crate::io::Writer;
    use crate::tags::{code, Tag};
    use crate::types::Rect;
    use crate::{Compression, SaveOptions, Swf};

    fn movie(tags: Vec<Tag>) -> Swf {
        let mut tags = tags;
        tags.push(Tag::new(code::END, vec![]));
        let bytes = Swf::new(
            10,
            Rect { x_min: 0, x_max: 800, y_min: 0, y_max: 600 },
            24.0,
            1,
            tags,
        )
        .save(&SaveOptions { compression: Compression::None, encrypt: false })
        .unwrap();
        Swf::parse(&bytes).unwrap()
    }

    fn edit_text_body(id: u16, text: &str) -> Vec<u8> {
        let mut w = Writer::new();
        w.u16(id);
        Rect { x_min: 0, x_max: 200, y_min: 0, y_max: 100 }.write(&mut w);
        w.u8(0x80);
        w.u8(0);
        w.string("var");
        w.string(text);
        w.data
    }

    fn text_hunks(report: &DiffReport) -> Vec<&[TextHunk]> {
        report
            .assets
            .iter()
            .filter_map(|asset| match &asset.change {
                AssetChange::Modified { text_hunks, .. } if !text_hunks.is_empty() => {
                    Some(text_hunks.as_slice())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn verdict_only_still_decodes_text_for_warnings() {
        let old = movie(vec![Tag::new(code::DEFINE_TEXT, vec![2, 0, 0x01])]);
        let new = movie(vec![Tag::new(code::DEFINE_TEXT, vec![2, 0, 0x02])]);
        let full = diff_swfs(&old, &new, &DiffOptions { include_hunks: true, ..Default::default() }).unwrap();
        let lean = diff_swfs(&old, &new, &DiffOptions { include_hunks: false, ..Default::default() }).unwrap();
        assert!(
            full.warnings.iter().any(|w| w.contains("old 0 DefineText: text unavailable")),
            "{full:#?}"
        );
        assert!(
            full.warnings.iter().any(|w| w.contains("new 0 DefineText: text unavailable")),
            "{full:#?}"
        );
        assert_eq!(lean.warnings, full.warnings);
        assert!(text_hunks(&lean).is_empty());
    }

    #[test]
    fn verdict_only_drops_computed_text_hunks() {
        let old = movie(vec![Tag::new(code::DEFINE_EDIT_TEXT, edit_text_body(2, "Old label"))]);
        let new = movie(vec![Tag::new(code::DEFINE_EDIT_TEXT, edit_text_body(2, "New label"))]);
        let full = diff_swfs(&old, &new, &DiffOptions { include_hunks: true, ..Default::default() }).unwrap();
        let lean = diff_swfs(&old, &new, &DiffOptions { include_hunks: false, ..Default::default() }).unwrap();
        assert!(!text_hunks(&full).is_empty(), "{full:#?}");
        assert!(text_hunks(&lean).is_empty(), "{lean:#?}");
        assert_eq!(lean.warnings, full.warnings);
    }
}
