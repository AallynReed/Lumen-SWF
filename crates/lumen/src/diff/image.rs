//! Decoded bitmap comparison for the SWF diff: dimensions, pixel equality, and the two PNGs
//! `--export-visuals` writes. Everything here is pure computation; the diff library never
//! touches the filesystem.

use std::io::Cursor;

use image::{ImageFormat, RgbaImage};
use rayon::prelude::*;

use crate::export::image::{self as bitmap, Bitmap, CompanionSource};
use crate::export::Kind;
use crate::tags::code;
use crate::{Result, Swf, Tag};

use super::{AssetChange, DiffReport, ImageDiff, VisualDiff};

/// Resolves how an `IggyExternalImage` tag looks up its companion `.raw.iggytex`:
/// when either side of a diff carries explicit per-SWF companions (`isolated`), each side
/// resolves strictly against its own `Swf` without touching the global companion table.
pub(super) fn companion_source<'a>(swf: &'a Swf, tag: &Tag, isolated: bool) -> CompanionSource<'a> {
    if !isolated || tag.code != code::IGGY_EXTERNAL_IMAGE {
        return CompanionSource::Global;
    }
    let bytes = crate::iggy::texture::External::read(&tag.body)
        .ok()
        .and_then(|ext| swf.iggy_companion(&ext.companion_name()));
    CompanionSource::Explicit(bytes)
}

/// Decodes both payloads and compares them pixel by pixel. The caller reaches this only
/// after the two encoded byte streams compared unequal, so `pixel_equal` means the change
/// was a pure re-encode. `JPEG XR` (and any other undecodable payload) is an error: the
/// caller records a warning and leaves the image comparison out.
pub(super) fn compare_images(
    old: &Tag,
    old_jpeg_tables: Option<&[u8]>,
    old_companion: CompanionSource<'_>,
    new: &Tag,
    new_jpeg_tables: Option<&[u8]>,
    new_companion: CompanionSource<'_>,
) -> Result<ImageDiff> {
    let old_image = Bitmap::read_for_diff_with_companion(old, old_jpeg_tables, old_companion)?.pixels()?;
    let new_image = Bitmap::read_for_diff_with_companion(new, new_jpeg_tables, new_companion)?.pixels()?;
    let old_dimensions = old_image.dimensions();
    let new_dimensions = new_image.dimensions();
    let pixel_equal = old_dimensions == new_dimensions && old_image.as_raw() == new_image.as_raw();
    let (changed_pixels, total_pixels, changed_ratio_bps) = if old_dimensions == new_dimensions {
        let total = u64::from(old_dimensions.0) * u64::from(old_dimensions.1);
        let changed = old_image
            .as_raw()
            .chunks(4)
            .zip(new_image.as_raw().chunks(4))
            .filter(|(old, new)| old != new)
            .count() as u64;
        let ratio = if total == 0 {
            0
        } else {
            ((u128::from(changed) * 10_000 + u128::from(total) / 2) / u128::from(total)) as u16
        };
        (Some(changed), Some(total), Some(ratio))
    } else {
        // Different sizes have no pixel-to-pixel correspondence to count.
        (None, None, None)
    };
    Ok(ImageDiff {
        old_dimensions,
        new_dimensions,
        pixel_equal,
        changed_pixels,
        total_pixels,
        changed_ratio_bps,
    })
}

/// The PNG pairs for every paired image whose decoded pixels are available. Assets whose
/// payload cannot be found or decoded are skipped: this is presentation output, not part
/// of the diff verdict. Tags are indexed once per side instead of one walk per image, and
/// the PNG encodes run in parallel when several images changed.
pub fn render_visual_diffs(old: &Swf, new: &Swf, report: &DiffReport) -> Vec<VisualDiff> {
    let (old_tables, new_tables, isolated, jobs) = collect_visual_jobs(old, new, report);
    let render = |(key, old_tag, new_tag): (String, &Tag, &Tag)| -> Option<VisualDiff> {
        render_one_visual(old, new, old_tables, new_tables, isolated, key, old_tag, new_tag)
    };
    // PNG encoding dominates this pass; parallelize when several images export at once. The
    // deterministic report order comes from collecting into a Vec (rayon preserves input
    // order for indexed collects).
    if jobs.len() > 1 {
        jobs.into_par_iter().filter_map(render).collect()
    } else {
        jobs.into_iter().filter_map(render).collect()
    }
}

/// Like [`render_visual_diffs`], but bounds PNG encoding concurrency to `threads`:
/// - `threads <= 1` runs strictly sequentially on the current thread without touching any
///   Rayon thread pool.
/// - `threads > 1` runs multi-image encoding inside a dedicated bounded Rayon pool of at most
///   `threads` workers instead of the global pool.
pub fn render_visual_diffs_with_threads(
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    threads: usize,
) -> Result<Vec<VisualDiff>> {
    render_visual_diffs_with_threads_hook(old, new, report, threads, &|| {})
}

#[allow(dead_code)]
fn render_visual_diffs_with_threads_hook(
    old: &Swf,
    new: &Swf,
    report: &DiffReport,
    threads: usize,
    on_job: &(dyn Fn() + Sync),
) -> Result<Vec<VisualDiff>> {
    let (old_tables, new_tables, isolated, jobs) = collect_visual_jobs(old, new, report);
    let render = |(key, old_tag, new_tag): (String, &Tag, &Tag)| -> Option<VisualDiff> {
        on_job();
        render_one_visual(old, new, old_tables, new_tables, isolated, key, old_tag, new_tag)
    };
    if threads <= 1 || jobs.len() <= 1 {
        Ok(jobs.into_iter().filter_map(render).collect())
    } else {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.min(jobs.len()))
            .thread_name(|i| format!("lumen-visual-{i}"))
            .build()
            .map_err(|e| crate::Error::Other(format!("failed to build visual diff thread pool: {e}")))?;
        Ok(pool.install(|| jobs.into_par_iter().filter_map(render).collect()))
    }
}

type VisualJob<'a> = (String, &'a Tag, &'a Tag);

fn collect_visual_jobs<'a>(
    old: &'a Swf,
    new: &'a Swf,
    report: &DiffReport,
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
            Some((asset.key.clone(), *old_tag, *new_tag))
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
    key: String,
    old_tag: &Tag,
    new_tag: &Tag,
) -> Option<VisualDiff> {
    let old_companion = companion_source(old, old_tag, isolated);
    let new_companion = companion_source(new, new_tag, isolated);
    let (Ok(old_image), Ok(new_image)) = (
        Bitmap::read_for_diff_with_companion(old_tag, old_tables, old_companion)
            .and_then(|bitmap| bitmap.pixels()),
        Bitmap::read_for_diff_with_companion(new_tag, new_tables, new_companion)
            .and_then(|bitmap| bitmap.pixels()),
    ) else {
        return None;
    };
    let (Some(old_png), Some(new_png)) = (encode_png(&old_image), encode_png(&new_image))
    else {
        return None;
    };
    Some(VisualDiff {
        key,
        old_png,
        new_png,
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
        render_visual_diffs, render_visual_diffs_with_threads,
        render_visual_diffs_with_threads_hook, unique_visual_stem, visual_stem,
    };
    use crate::diff::diff_swfs;
    use crate::diff::{write_unified, AssetChange, DiffOptions, DiffReport, RenderOptions};
    use crate::export::Kind;
    use crate::tags::code;
    use crate::types::Rect;
    use crate::{Compression, SaveOptions, Swf, Tag};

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

    fn image_of(report: &DiffReport) -> &crate::diff::ImageDiff {
        let asset = report
            .assets
            .iter()
            .find(|asset| asset.kind == Kind::Images)
            .unwrap_or_else(|| panic!("single image asset: {report:#?}"));
        let AssetChange::Modified {
            image: Some(image), ..
        } = &asset.change
        else {
            panic!("decoded image comparison: {report:#?}");
        };
        image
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
    fn missing_iggy_companions_cannot_compare_equal_via_preview_pixels() {
        let external = |name: &str| {
            // Version, character id, 1x1 dimensions, then flags, length and scale.
            let mut body = vec![1, 2, 0, 1, 0, 1, 0];
            body.resize(30, 0);
            body.extend_from_slice(name.as_bytes());
            // NUL, resource type, offset, format, width, height and replacement length.
            body.extend_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0]);
            movie(vec![Tag::new(code::IGGY_EXTERNAL_IMAGE, body)], 24.0)
        };
        let old = external("missing-old.raw.iggytex");
        let new = external("missing-new.raw.iggytex");
        let report = run(&old, &new);
        assert!(
            report.warnings.iter().any(|w| w.contains("iggytex")),
            "{report:#?}"
        );
        assert!(matches!(
            report.assets[0].change,
            AssetChange::Modified { image: None, .. }
        ));
        assert!(render_visual_diffs(&old, &new, &report).is_empty());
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
    fn changed_pixels_are_counted_with_equal_dimensions() {
        let old = movie(
            vec![lossless2(2, &[[10, 20, 30, 255], [1, 2, 3, 255]], 2, 1)],
            24.0,
        );
        let new = movie(
            vec![lossless2(2, &[[10, 20, 30, 255], [4, 5, 6, 255]], 2, 1)],
            24.0,
        );
        let report = run(&old, &new);
        let image = image_of(&report);
        assert_eq!(image.old_dimensions, (2, 1), "{report:#?}");
        assert_eq!(image.new_dimensions, (2, 1), "{report:#?}");
        assert!(!image.pixel_equal, "{report:#?}");
        assert_eq!(image.changed_pixels, Some(1), "{report:#?}");
        assert_eq!(image.total_pixels, Some(2), "{report:#?}");
        assert_eq!(image.changed_ratio_bps, Some(5_000), "{report:#?}");
        assert_eq!(
            render_visual_diffs(&old, &new, &report).len(),
            1,
            "{report:#?}"
        );

        let mut text = Vec::new();
        write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.contains("image: 2x1 (1/2 pixels changed, 50.00%)"),
            "{text}"
        );
    }

    #[test]
    fn a_short_lossless_row_never_compares_equal_by_zero_fill() {
        let bitmap = |data: &[u8]| movie(vec![lossless2_raw(2, data, 1, 1)], 24.0);
        let complete = bitmap(&[255, 10, 20, 0]);
        let short = bitmap(&[255, 10, 20]);
        let shorter = bitmap(&[255, 10]);
        for (old, new) in [(&complete, &short), (&short, &complete), (&short, &shorter)] {
            let report = run(old, new);
            assert!(report.warnings.iter().any(|w| w.contains("image pixels unavailable")), "{report:#?}");
            assert!(matches!(&report.assets[0].change, AssetChange::Modified { image: None, .. }));
            assert!(render_visual_diffs(old, new, &report).is_empty());
        }
    }

    #[test]
    fn equal_pixels_from_different_encoded_bytes_are_pixel_equal() {
        let pixels = [[10, 20, 30, 255], [40, 50, 60, 128]];
        // Same RGBA image, but one side carries trailing bytes after the zlib stream: the
        // encoded payload (and its hash) differs while the decoded pixels do not.
        let old = movie(vec![lossless2(2, &pixels, 2, 1)], 24.0);
        let mut tag = lossless2(2, &pixels, 2, 1);
        tag.body.extend_from_slice(&[0, 0]);
        let new = movie(vec![tag], 24.0);
        let report = run(&old, &new);
        let image = image_of(&report);
        assert!(image.pixel_equal, "{report:#?}");
        assert_eq!(image.changed_pixels, Some(0), "{report:#?}");
        assert_eq!(image.changed_ratio_bps, Some(0), "{report:#?}");
        // A re-encode produces no PNG pair: there is no visual change to show.
        assert!(
            render_visual_diffs(&old, &new, &report).is_empty(),
            "{report:#?}"
        );
        let mut text = Vec::new();
        write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("image: 2x1 (pixels identical)"), "{text}");
    }

    #[test]
    fn different_dimensions_report_no_pixel_counts() {
        let old = movie(vec![lossless2(2, &[[1, 2, 3, 255]], 1, 1)], 24.0);
        let new = movie(
            vec![lossless2(2, &[[1, 2, 3, 255], [4, 5, 6, 255]], 2, 1)],
            24.0,
        );
        let report = run(&old, &new);
        let image = image_of(&report);
        assert_eq!(image.old_dimensions, (1, 1), "{report:#?}");
        assert_eq!(image.new_dimensions, (2, 1), "{report:#?}");
        assert_eq!(image.changed_pixels, None, "{report:#?}");
        let mut text = Vec::new();
        write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.contains("image: 1x1 -> 2x1 (dimensions changed)"),
            "{text}"
        );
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
        let visuals = render_visual_diffs(&old, &new, &report);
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
        for threads in [0, 1] {
            let observed = std::sync::Mutex::new(Vec::new());
            let visuals = render_visual_diffs_with_threads_hook(
                &old,
                &new,
                &report,
                threads,
                &|| observed.lock().unwrap().push(std::thread::current().id()),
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
        let visuals = render_visual_diffs_with_threads_hook(
            &old,
            &new,
            &report,
            2,
            &|| {
                let current = std::thread::current();
                observed
                    .lock()
                    .unwrap()
                    .push((current.id(), current.name().map(str::to_owned)));
            },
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
    fn per_swf_iggy_companions_do_not_cross_contaminate_and_trigger_pixel_diff() {
        let external_tag = |name: &str| {
            let mut body = vec![1, 2, 0, 1, 0, 1, 0];
            body.resize(30, 0);
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0]);
            Tag::new(code::IGGY_EXTERNAL_IMAGE, body)
        };
        // Same tag body and same companion filename on both sides; ONLY the per-SWF companion
        // texture bytes differ.
        let mut old = movie(vec![external_tag("shared_hud.raw.iggytex")], 24.0);
        let mut new = movie(vec![external_tag("shared_hud.raw.iggytex")], 24.0);
        old.attach_iggy_companion("shared_hud.raw.iggytex", vec![10, 20, 30, 255]);
        new.attach_iggy_companion("shared_hud.raw.iggytex", vec![90, 80, 70, 255]);

        let report = run(&old, &new);
        let image = image_of(&report);
        assert_eq!(image.old_dimensions, (1, 1));
        assert_eq!(image.new_dimensions, (1, 1));
        assert!(!image.pixel_equal);
        assert_eq!(image.changed_pixels, Some(1));
        assert_eq!(image.total_pixels, Some(1));

        let visuals = render_visual_diffs(&old, &new, &report);
        assert_eq!(visuals.len(), 1);
        let old_px = image::load_from_memory(&visuals[0].old_png).unwrap().to_rgba8();
        let new_px = image::load_from_memory(&visuals[0].new_png).unwrap().to_rgba8();
        assert_eq!(old_px.get_pixel(0, 0).0, [10, 20, 30, 255]);
        assert_eq!(new_px.get_pixel(0, 0).0, [90, 80, 70, 255]);

        // If the new side is missing its companion, it must NOT silently reuse the old side's
        // or global companion; it must report Modified with image: None and a missing warning.
        crate::iggy::texture::register_companion("shared_hud.raw.iggytex", vec![10, 20, 30, 255]);
        let missing_new = movie(vec![external_tag("shared_hud.raw.iggytex")], 24.0);
        let missing_report = run(&old, &missing_new);
        assert!(
            missing_report.warnings.iter().any(|w| w.contains("iggytex")),
            "{missing_report:#?}"
        );
        assert!(matches!(
            missing_report.assets[0].change,
            AssetChange::Modified { image: None, .. }
        ));
        assert!(render_visual_diffs(&old, &missing_new, &missing_report).is_empty());
    }

    #[test]
    fn open_iggy_swf_uses_each_side_companion_and_missing_is_not_global_fallback() {
        let mut body = vec![1, 2, 0, 1, 0, 1, 0];
        body.resize(30, 0);
        body.extend_from_slice(b"movie.raw.iggytex");
        body.extend_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0]);
        let swf = Swf::new(
            10,
            Rect { x_min: 0, x_max: 800, y_min: 0, y_max: 600 },
            24.0,
            1,
            vec![Tag::new(code::IGGY_EXTERNAL_IMAGE, body), Tag::new(code::END, vec![])],
        );
        let (mut iggy, warnings) = crate::iggy::from_swf::create(
            &swf,
            crate::iggy::file::Variant::X64,
            "movie.swf",
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let iggy = iggy.save().unwrap();

        let root = std::env::temp_dir().join(format!("lumen-open-iggy-diff-{}", std::process::id()));
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        let missing_dir = root.join("missing");
        for d in [&old_dir, &new_dir, &missing_dir] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("movie.iggy"), &iggy).unwrap();
        }
        std::fs::write(old_dir.join("movie.raw.iggytex"), [10, 20, 30, 255]).unwrap();
        std::fs::write(new_dir.join("movie.raw.iggytex"), [90, 80, 70, 255]).unwrap();

        let old = crate::bundle::open_iggy_swf(&old_dir.join("movie.iggy"), &iggy).unwrap();
        let new = crate::bundle::open_iggy_swf(&new_dir.join("movie.iggy"), &iggy).unwrap();
        assert_eq!(old.iggy_companion("movie.raw.iggytex"), Some(&[10, 20, 30, 255][..]));
        assert_eq!(new.iggy_companion("movie.raw.iggytex"), Some(&[90, 80, 70, 255][..]));

        let report = run(&old, &new);
        let image = image_of(&report);
        assert!(!image.pixel_equal);
        assert_eq!(image.changed_pixels, Some(1));
        let visuals = render_visual_diffs(&old, &new, &report);
        assert_eq!(visuals.len(), 1);
        let old_px = image::load_from_memory(&visuals[0].old_png).unwrap().to_rgba8();
        let new_px = image::load_from_memory(&visuals[0].new_png).unwrap().to_rgba8();
        assert_eq!(old_px.get_pixel(0, 0).0, [10, 20, 30, 255]);
        assert_eq!(new_px.get_pixel(0, 0).0, [90, 80, 70, 255]);

        // A registered global texture must not satisfy a missing sidecar.
        crate::iggy::texture::register_companion("movie.raw.iggytex", vec![10, 20, 30, 255]);
        let missing = crate::bundle::open_iggy_swf(&missing_dir.join("movie.iggy"), &iggy).unwrap();
        assert!(missing.has_iggy_companions());
        assert!(missing.iggy_companion("movie.raw.iggytex").is_none());
        let missing_report = run(&old, &missing);
        assert!(
            missing_report.warnings.iter().any(|w| w.contains("iggytex")),
            "{missing_report:#?}"
        );
        assert!(matches!(
            missing_report.assets[0].change,
            AssetChange::Modified { image: None, .. }
        ));
        assert!(render_visual_diffs(&old, &missing, &missing_report).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn jpeg3_and_jpeg4_out_of_bounds_alpha_offset_marks_diff_image_unavailable() {
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(1, 1, image::Rgb([100, 110, 120]))
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let jpeg = jpeg.into_inner();
        let valid_alpha = deflate(&[255]);

        for tag_code in [code::DEFINE_BITS_JPEG3, code::DEFINE_BITS_JPEG4] {
            let mut ok_body = 2u16.to_le_bytes().to_vec();
            ok_body.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
            if tag_code == code::DEFINE_BITS_JPEG4 {
                ok_body.extend_from_slice(&0u16.to_le_bytes());
            }
            ok_body.extend_from_slice(&jpeg);
            ok_body.extend_from_slice(&valid_alpha);

            let mut oob_body = 2u16.to_le_bytes().to_vec();
            oob_body.extend_from_slice(&((jpeg.len() as u32) + 10).to_le_bytes());
            if tag_code == code::DEFINE_BITS_JPEG4 {
                oob_body.extend_from_slice(&0u16.to_le_bytes());
            }
            oob_body.extend_from_slice(&jpeg);

            let old = movie(vec![Tag::new(tag_code, ok_body)], 24.0);
            let new = movie(vec![Tag::new(tag_code, oob_body)], 24.0);
            let report = run(&old, &new);
            assert!(
                report.warnings.iter().any(|w| w.contains("JPEG alpha offset")),
                "code {tag_code}: {report:#?}"
            );
            assert!(
                matches!(report.assets[0].change, AssetChange::Modified { image: None, .. }),
                "code {tag_code}: {report:#?}"
            );
            assert!(render_visual_diffs(&old, &new, &report).is_empty());
        }
    }
}
