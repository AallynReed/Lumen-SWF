//! Cross-side ABC inventory collection and incomplete-container pairing.
//!
//! Internalized so the shared `export::inspection::inventory` standalone path keeps its
//! existing ownership and behavior. The diff collects both sides together, deduplicates
//! identical raw DoABC payloads across them, parses each unique payload once, and keeps
//! raw-container forensics for corrupt containers and untraversable sprites.

#![allow(dead_code)]

use std::sync::Arc;

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};

use crate::abc::decomp::script;
use crate::abc::{tag_abc, tag_name_range, Abc, ParseNotes, TraitData};
use crate::export::inspection::inventory::{AbcRecord, PackRecord, PassToken};
use crate::export::inspection::report::{Diagnostic, DiagnosticKind, Location, Stage};
use crate::export::inspection::{AbcId, AbcView, InputId, InputView, PackId};
use crate::tags::code;
use crate::Swf;

use super::super::tag_meta::raw_tag_digest;
use super::super::{DiffReport, ScriptIncomplete};

/// Raw-container evidence for an incomplete tag: everything the reader retained about the
/// original tag bytes, not just its body. Two truncated tags with the same body bytes but a
/// different long/short header encoding, declared length, or truncation flag are distinct raw
/// inputs, so `raw_bytes_differ` must see them as different.
struct IncompleteAbc {
    location: String,
    doabc2_name: Option<String>,
    raw_hash: [u8; 32],
    reason: String,
}

fn incomplete_abc_list(inventory: &InputView<'_>) -> Vec<IncompleteAbc> {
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
                    super::super::digest::content(&raw_bytes)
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
            out.push(IncompleteAbc { location, doabc2_name, raw_hash, reason });
        }
    }
    out
}

/// Why this ABC's scripts cannot be compared, or `None` when its packs indexed normally.
fn parse_or_block_reason(view: &AbcView<'_>) -> Option<String> {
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

fn pair_incomplete_list(
    old_side: &[IncompleteAbc],
    new_side: &[IncompleteAbc],
    report: &mut DiffReport,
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

/// Cross-side deduplication mapping produced by [`collect_pair`].
pub(super) struct PairRawDedup {
    pub unique_abcs: Vec<Option<Arc<Abc>>>,
    pub old_unique_of_ordinal: Vec<Option<usize>>,
    pub new_unique_of_ordinal: Vec<Option<usize>>,
}

/// Both sides' inventories plus the shared ABC dedup mapping and untraversable sprite scans.
pub(super) struct PairInventory<'a, 'b> {
    pub old: InputView<'a>,
    pub new: InputView<'b>,
    pub dedup: PairRawDedup,
    pub old_untraversable_sprites: Vec<(Vec<usize>, [u8; 32])>,
    pub new_untraversable_sprites: Vec<(Vec<usize>, [u8; 32])>,
}

impl<'a, 'b> PairInventory<'a, 'b> {
    /// Fills `report.incomplete` with uncomparable ABC scripts and untraversable deep sprites.
    pub(super) fn record_incomplete(&self, report: &mut DiffReport) {
        record_incomplete_views(
            &self.old,
            &self.new,
            &self.old_untraversable_sprites,
            &self.new_untraversable_sprites,
            report,
        );
    }
}

struct ScannedAbcTag<'a> {
    tag_path: Vec<usize>,
    ordinal: u32,
    name: Option<String>,
    name_raw_range: Option<(usize, usize)>,
    raw_abc: Option<&'a [u8]>,
}

struct SwfScan<'a> {
    short_container: bool,
    diagnostics: Vec<Diagnostic>,
    untraversable_sprites: Vec<(Vec<usize>, [u8; 32])>,
    tags: Vec<ScannedAbcTag<'a>>,
}

#[derive(Clone)]
enum PendingLoc {
    Abc,
    Trait { script: usize, pack: usize, trait_idx: usize },
}

#[derive(Clone)]
struct PendingDiag {
    stage: Stage,
    kind: DiagnosticKind,
    loc: PendingLoc,
    message: String,
}

struct UniqueAbcParsed {
    abc: Option<Arc<Abc>>,
    notes: ParseNotes,
    parse_error: Option<String>,
    ref_damaged: bool,
    enumeration_blocked: bool,
    packs: Vec<(usize, usize, script::Pack)>,
    diags: Vec<PendingDiag>,
}

#[inline]
fn hash_128_bytes(bytes: &[u8]) -> u128 {
    use std::hash::Hasher;
    #[inline]
    fn splitmix64(mut x: u64) -> u64 {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }
    let mut h1 = rustc_hash::FxHasher::default();
    let mut h2 = rustc_hash::FxHasher::default();
    h1.write_u64(0x243f_6a88_85a3_08d3);
    h2.write_u64(0x1319_8a2e_0370_7344);
    h1.write_usize(bytes.len());
    h1.write(bytes);
    h2.write_usize(bytes.len());
    h2.write(bytes);
    let a = splitmix64(h1.finish());
    let b = splitmix64(h2.finish() ^ a.rotate_left(31));
    ((a as u128) << 64) | (b as u128)
}

fn intern_raw_abc<'s>(
    data: &'s [u8],
    unique_payloads: &mut Vec<&'s [u8]>,
    by_hash: &mut FxHashMap<(u128, usize), Vec<usize>>,
) -> usize {
    let h = hash_128_bytes(data);
    let bucket = by_hash.entry((h, data.len())).or_default();
    for &idx in bucket.iter() {
        if unique_payloads[idx] == data {
            return idx;
        }
    }
    let idx = unique_payloads.len();
    unique_payloads.push(data);
    bucket.push(idx);
    idx
}

fn scan_swf_tags(id: InputId, swf: &Swf) -> SwfScan<'_> {
    let short_container = swf.warnings.iter().any(|w| {
        w.starts_with("zlib stream ended early")
            || w.starts_with("LZMA stream ended early")
            || w.starts_with("decompressed ")
            || w.starts_with("file is ")
    });
    let mut diagnostics = Vec::new();
    for w in &swf.warnings {
        diagnostics.push(Diagnostic::new(
            Stage::Input,
            DiagnosticKind::SwfWarning,
            Location::input(id),
            w.clone(),
        ));
    }
    if !swf.timeline.trailer.is_empty() {
        diagnostics.push(Diagnostic::new(
            Stage::Input,
            DiagnosticKind::TrailerBytes,
            Location::input(id),
            format!("{} trailing bytes after the root End tag", swf.timeline.trailer.len()),
        ));
    }
    let mut untraversable_sprites = Vec::new();
    let mut tags = Vec::new();
    swf.walk(|path, t| {
        if let Some(s) = &t.sprite {
            if !s.has_end {
                let msg = format!("sprite at {path:?} has no End tag");
                diagnostics.push(Diagnostic::new(
                    Stage::Tag,
                    DiagnosticKind::SpriteUntraversable,
                    Location::tag(id, path.to_vec()),
                    msg,
                ));
            }
            if !s.trailer.is_empty() {
                let msg = format!("sprite at {path:?} holds {} bytes after its End tag", s.trailer.len());
                diagnostics.push(Diagnostic::new(
                    Stage::Tag,
                    DiagnosticKind::TrailerBytes,
                    Location::tag(id, path.to_vec()),
                    msg,
                ));
            }
        } else if t.code == code::DEFINE_SPRITE {
            untraversable_sprites.push((path.to_vec(), Sha256::digest(&t.body).into()));
            let msg = if t.body.len() < 4 {
                format!(
                    "sprite at {path:?} body is {} bytes, too small for its id/frame-count header",
                    t.body.len()
                )
            } else {
                format!("sprite at {path:?} was not parsed (nesting depth limit)")
            };
            diagnostics.push(Diagnostic::new(
                Stage::Tag,
                DiagnosticKind::SpriteUntraversable,
                Location::tag(id, path.to_vec()),
                msg,
            ));
        }
        if t.error.is_some() {
            let msg = format!(
                "{} at 0x{:x}: {}",
                t.name(),
                t.offset,
                t.error.as_deref().unwrap_or_default()
            );
            diagnostics.push(Diagnostic::new(
                Stage::Tag,
                DiagnosticKind::TagTruncated,
                Location::tag(id, path.to_vec()),
                msg,
            ));
        }
        if t.code != code::DO_ABC && t.code != code::DO_ABC2 {
            return;
        }
        let ordinal = tags.len() as u32;
        let (name, name_raw_range, raw_abc) = match tag_abc(t) {
            Some((data, name)) if t.code != code::DO_ABC2 || tag_name_range(t).is_some() => {
                (name, tag_name_range(t), Some(data))
            }
            _ => (None, None, None),
        };
        tags.push(ScannedAbcTag {
            tag_path: path.to_vec(),
            ordinal,
            name,
            name_raw_range,
            raw_abc,
        });
    });
    SwfScan { short_container, diagnostics, untraversable_sprites, tags }
}

fn parse_and_validate_abc(data: &[u8]) -> UniqueAbcParsed {
    let (parsed, notes) = Abc::parse_with_notes(data);
    let abc = match parsed {
        Ok(a) => Arc::new(a),
        Err(e) => {
            return UniqueAbcParsed {
                abc: None,
                notes,
                parse_error: Some(e.to_string()),
                ref_damaged: false,
                enumeration_blocked: false,
                packs: Vec::new(),
                diags: Vec::new(),
            };
        }
    };
    let mut diags = Vec::new();
    let groups = abc
        .scripts
        .iter()
        .enumerate()
        .map(|(i, s)| ("script", i, &s.traits))
        .chain(abc.instances.iter().enumerate().map(|(i, s)| ("instance", i, &s.traits)))
        .chain(abc.classes.iter().enumerate().map(|(i, s)| ("class", i, &s.traits)))
        .chain(abc.bodies.iter().enumerate().map(|(i, b)| ("body", i, &b.traits)));
    for (owner, index, traits) in groups {
        for (t, tr) in traits.iter().enumerate() {
            if let TraitData::Class { class, .. } = tr.data {
                if class >= abc.instances.len() || class >= abc.classes.len() {
                    diags.push(PendingDiag {
                        stage: Stage::Trait,
                        kind: DiagnosticKind::ClassOutOfRange,
                        loc: PendingLoc::Abc,
                        message: format!(
                            "{owner} {index} trait {t} references class {class} of {} classes, {} instances",
                            abc.classes.len(),
                            abc.instances.len()
                        ),
                    });
                }
            }
        }
    }
    if !diags.is_empty() {
        return UniqueAbcParsed {
            abc: Some(abc),
            notes,
            parse_error: None,
            ref_damaged: true,
            enumeration_blocked: true,
            packs: Vec::new(),
            diags,
        };
    }

    let mut damaged = false;
    let mut packs = Vec::new();
    for si in 0..abc.scripts.len() {
        let Some(s) = abc.scripts.get(si) else { continue };
        if s.init >= abc.methods.len() {
            damaged = true;
            diags.push(PendingDiag {
                stage: Stage::Abc,
                kind: DiagnosticKind::InitOutOfRange,
                loc: PendingLoc::Abc,
                message: format!("script {si} init method {} of {}", s.init, abc.methods.len()),
            });
        }
        let mut owner: Vec<Option<usize>> = vec![None; s.traits.len()];
        for (pi, p) in script::packs_for_abc(&abc, si).into_iter().enumerate() {
            for &t in &p.traits {
                if let Some(o) = owner.get_mut(t) {
                    *o = Some(pi);
                }
            }
            packs.push((si, pi, p));
        }
        for (t, tr) in s.traits.iter().enumerate() {
            let loc = match owner[t] {
                Some(pi) => PendingLoc::Trait { script: si, pack: pi, trait_idx: t },
                None => PendingLoc::Abc,
            };
            if let Some(m) = tr.method() {
                if m >= abc.methods.len() {
                    damaged = true;
                    diags.push(PendingDiag {
                        stage: Stage::Trait,
                        kind: DiagnosticKind::MethodOutOfRange,
                        loc: loc.clone(),
                        message: format!(
                            "script {si} trait {t} references method {m} of {}",
                            abc.methods.len()
                        ),
                    });
                }
            }
            if let TraitData::Class { class, .. } = &tr.data {
                if *class >= abc.classes.len() {
                    damaged = true;
                    diags.push(PendingDiag {
                        stage: Stage::Trait,
                        kind: DiagnosticKind::ClassOutOfRange,
                        loc,
                        message: format!(
                            "script {si} trait {t} references class {class} of {}",
                            abc.classes.len()
                        ),
                    });
                }
            }
        }
    }
    for (ii, i) in abc.instances.iter().enumerate() {
        if i.iinit >= abc.methods.len() {
            damaged = true;
            diags.push(PendingDiag {
                stage: Stage::Abc,
                kind: DiagnosticKind::InitOutOfRange,
                loc: PendingLoc::Abc,
                message: format!("instance {ii} iinit method {} of {}", i.iinit, abc.methods.len()),
            });
        }
        for (t, tr) in i.traits.iter().enumerate() {
            if let Some(m) = tr.method() {
                if m >= abc.methods.len() {
                    damaged = true;
                    diags.push(PendingDiag {
                        stage: Stage::Trait,
                        kind: DiagnosticKind::MethodOutOfRange,
                        loc: PendingLoc::Abc,
                        message: format!(
                            "instance {ii} trait {t} references method {m} of {}",
                            abc.methods.len()
                        ),
                    });
                }
            }
        }
    }
    for (ci, c) in abc.classes.iter().enumerate() {
        if c.cinit >= abc.methods.len() {
            damaged = true;
            diags.push(PendingDiag {
                stage: Stage::Abc,
                kind: DiagnosticKind::InitOutOfRange,
                loc: PendingLoc::Abc,
                message: format!("class {ci} cinit method {} of {}", c.cinit, abc.methods.len()),
            });
        }
        for (t, tr) in c.traits.iter().enumerate() {
            if let Some(m) = tr.method() {
                if m >= abc.methods.len() {
                    damaged = true;
                    diags.push(PendingDiag {
                        stage: Stage::Trait,
                        kind: DiagnosticKind::MethodOutOfRange,
                        loc: PendingLoc::Abc,
                        message: format!(
                            "class {ci} trait {t} references method {m} of {}",
                            abc.methods.len()
                        ),
                    });
                }
            }
        }
    }
    // Activation traits reference the same method pool as script and class traits.
    for (bi, body) in abc.bodies.iter().enumerate() {
        for (t, tr) in body.traits.iter().enumerate() {
            if let Some(m) = tr.method().filter(|&m| m >= abc.methods.len()) {
                damaged = true;
                diags.push(PendingDiag {
                    stage: Stage::Trait,
                    kind: DiagnosticKind::MethodOutOfRange,
                    loc: PendingLoc::Abc,
                    message: format!("body {bi} trait {t} references method {m} of {}", abc.methods.len()),
                });
            }
        }
    }
    UniqueAbcParsed {
        abc: Some(abc),
        notes,
        parse_error: None,
        ref_damaged: damaged,
        enumeration_blocked: false,
        packs,
        diags,
    }
}

fn materialize_view<'a>(
    id: InputId,
    key: &str,
    swf: &'a Swf,
    scan: SwfScan<'a>,
    tag_unique: &[Option<usize>],
    unique_parsed: &[UniqueAbcParsed],
) -> (InputView<'a>, Vec<(Vec<usize>, [u8; 32])>) {
    let pass = PassToken::next_pass();
    let mut abcs = Vec::with_capacity(scan.tags.len());
    let mut parsed: Vec<(Vec<usize>, Arc<Abc>)> = Vec::new();
    let mut diagnostics = scan.diagnostics;
    for (tag, &u_idx) in scan.tags.into_iter().zip(tag_unique) {
        let abc_id = AbcId { input: id, tag_path: tag.tag_path.clone(), ordinal: tag.ordinal };
        let record = match u_idx {
            None => AbcRecord {
                id: abc_id,
                name: None,
                name_raw_range: None,
                parsed_slot: None,
                notes: ParseNotes::default(),
                parse_error: Some("DoABC2 flags/name header is not readable".into()),
                ref_damaged: false,
                enumeration_blocked: false,
                packs: Vec::new(),
            },
            Some(uid) => {
                let u = &unique_parsed[uid];
                let parsed_slot = u.abc.as_ref().map(|abc| {
                    let slot = parsed.len();
                    parsed.push((tag.tag_path.clone(), Arc::clone(abc)));
                    slot
                });
                for d in &u.diags {
                    let loc = match d.loc {
                        PendingLoc::Abc => {
                            Location::abc(abc_id.input, abc_id.tag_path.clone(), abc_id.ordinal)
                        }
                        PendingLoc::Trait { script, pack, trait_idx } => Location::trait_at(
                            abc_id.input,
                            abc_id.tag_path.clone(),
                            abc_id.ordinal,
                            script,
                            pack,
                            trait_idx,
                            None,
                        ),
                    };
                    diagnostics.push(Diagnostic::new(d.stage, d.kind, loc, d.message.clone()));
                }
                let packs = u
                    .packs
                    .iter()
                    .map(|(si, pi, p)| PackRecord {
                        id: PackId::new(&abc_id, *si, *pi, pass),
                        pack: p.clone(),
                        path: None,
                    })
                    .collect();
                AbcRecord {
                    id: abc_id,
                    name: tag.name,
                    name_raw_range: tag.name_raw_range,
                    parsed_slot,
                    notes: u.notes.clone(),
                    parse_error: u.parse_error.clone(),
                    ref_damaged: u.ref_damaged,
                    enumeration_blocked: u.enumeration_blocked,
                    packs,
                }
            }
        };
        diagnostics.extend(record_diagnostics(&record));
        abcs.push(record);
    }
    let inv = InputView::from_shared_parts(
        id,
        key,
        swf,
        abcs,
        parsed,
        diagnostics,
        scan.short_container,
    );
    (inv, scan.untraversable_sprites)
}

/// Mirrors `InputView::push_record_diagnostics` for one record during shared materialization.
fn record_diagnostics(record: &AbcRecord) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let loc_abc = Location::abc(record.id.input, record.id.tag_path.clone(), record.id.ordinal);
    if let Some(e) = &record.parse_error {
        diagnostics.push(Diagnostic::new(
            Stage::Abc,
            DiagnosticKind::AbcParseFailed,
            loc_abc.clone(),
            e.clone(),
        ));
    }
    if let Some(i) = record.notes.body_truncated_at {
        diagnostics.push(Diagnostic::new(
            Stage::Abc,
            DiagnosticKind::BodiesTruncated,
            loc_abc.clone(),
            format!("body section truncated at body {i} of {}", record.notes.body_count_declared),
        ));
    }
    if record.notes.trailing_bytes > 0 {
        diagnostics.push(Diagnostic::new(
            Stage::Abc,
            DiagnosticKind::AbcTrailingData,
            loc_abc.clone(),
            format!("{} bytes after the last parsed item", record.notes.trailing_bytes),
        ));
    }
    for (body_i, method) in &record.notes.method_out_of_range {
        diagnostics.push(Diagnostic::new(
            Stage::Body,
            DiagnosticKind::MethodOutOfRange,
            Location::body(
                record.id.input,
                record.id.tag_path.clone(),
                record.id.ordinal,
                *method,
                Some(*body_i),
                None,
            ),
            format!("body {body_i} references method {method} of {}", record.notes.method_count),
        ));
    }
    for (body_i, method) in &record.notes.duplicate_method_bodies {
        diagnostics.push(Diagnostic::new(
            Stage::Body,
            DiagnosticKind::DuplicateMethodBody,
            Location::body(
                record.id.input,
                record.id.tag_path.clone(),
                record.id.ordinal,
                *method,
                Some(*body_i),
                None,
            ),
            format!(
                "body {body_i} is a second body for method {method}; parsing keeps the last one"
            ),
        ));
    }
    if record.parsed_slot.is_some() && !record.enumeration_blocked && record.packs.is_empty() {
        diagnostics.push(Diagnostic::new(
            Stage::Abc,
            DiagnosticKind::ZeroPacks,
            loc_abc,
            "the ABC parses but defines no scripts, so it yields no packs",
        ));
    }
    diagnostics
}

/// Collects `old` and `new` inventories together, deduplicating identical raw DoABC/DoABC2
/// payloads across both sides and parsing/preflighting/pack-enumerating each unique ABC
/// payload once (in parallel when `parallel` is `true`).
pub(super) fn collect_pair<'a, 'b>(
    old_id: InputId,
    old_swf: &'a Swf,
    new_id: InputId,
    new_swf: &'b Swf,
    parallel: bool,
) -> PairInventory<'a, 'b> {
    let old_scan = scan_swf_tags(old_id, old_swf);
    let new_scan = scan_swf_tags(new_id, new_swf);

    // Deduplicate raw ABC payloads across both sides by (128-bit hash, length) + exact bytes.
    let mut unique_payloads: Vec<&[u8]> = Vec::new();
    let mut by_hash: FxHashMap<(u128, usize), Vec<usize>> = FxHashMap::default();
    let old_tag_unique: Vec<Option<usize>> = old_scan
        .tags
        .iter()
        .map(|t| t.raw_abc.map(|data| intern_raw_abc(data, &mut unique_payloads, &mut by_hash)))
        .collect();
    let new_tag_unique: Vec<Option<usize>> = new_scan
        .tags
        .iter()
        .map(|t| t.raw_abc.map(|data| intern_raw_abc(data, &mut unique_payloads, &mut by_hash)))
        .collect();

    let unique_parsed: Vec<UniqueAbcParsed> = if parallel && unique_payloads.len() > 1 {
        unique_payloads.par_iter().map(|&data| parse_and_validate_abc(data)).collect()
    } else {
        unique_payloads.iter().map(|&data| parse_and_validate_abc(data)).collect()
    };

    let (old_inv, old_sprites) = materialize_view(
        old_id,
        "old",
        old_swf,
        old_scan,
        &old_tag_unique,
        &unique_parsed,
    );
    let (new_inv, new_sprites) = materialize_view(
        new_id,
        "new",
        new_swf,
        new_scan,
        &new_tag_unique,
        &unique_parsed,
    );
    let dedup = PairRawDedup {
        unique_abcs: unique_parsed.into_iter().map(|u| u.abc).collect(),
        old_unique_of_ordinal: old_tag_unique,
        new_unique_of_ordinal: new_tag_unique,
    };
    PairInventory {
        old: old_inv,
        new: new_inv,
        dedup,
        old_untraversable_sprites: old_sprites,
        new_untraversable_sprites: new_sprites,
    }
}

pub(super) fn record_incomplete_views(
    old_inv: &InputView<'_>,
    new_inv: &InputView<'_>,
    old_sprites: &[(Vec<usize>, [u8; 32])],
    new_sprites: &[(Vec<usize>, [u8; 32])],
    report: &mut DiffReport,
) {
    let old_abcs = incomplete_abc_list(old_inv);
    let new_abcs = incomplete_abc_list(new_inv);
    pair_incomplete_list(&old_abcs, &new_abcs, report);

    let to_sprite_incomplete = |inv: &InputView<'_>, sprites: &[(Vec<usize>, [u8; 32])]| -> Vec<IncompleteAbc> {
        sprites
            .iter()
            .map(|(path, hash)| IncompleteAbc {
                location: format!(
                    "[{}]",
                    path.iter().map(usize::to_string).collect::<Vec<_>>().join("/")
                ),
                doabc2_name: None,
                raw_hash: inv.swf().tag(path).map(raw_tag_digest).unwrap_or(*hash),
                reason: "DefineSprite could not be traversed (nesting depth limit or truncated header)".into(),
            })
            .collect()
    };
    let old_sprites = to_sprite_incomplete(old_inv, old_sprites);
    let new_sprites = to_sprite_incomplete(new_inv, new_sprites);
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
    use crate::export::inspection::InputId;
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
        let pair = collect_pair(InputId(0), old, InputId(1), new, false);
        let mut report = DiffReport::default();
        pair.record_incomplete(&mut report);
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
    fn invalid_activation_method_reference_marks_pair_incomplete() {
        use crate::abc::pool::qname_of;
        use crate::abc::{ns_kind, MethodInfo, MethodBody, TraitData};

        let mut abc = crate::abc::Abc::empty();
        abc.methods.push(MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        let name = qname_of(&mut abc, "local", ns_kind::PACKAGE, "");
        let bad_method = abc.methods.len();
        abc.bodies.push(MethodBody {
            method: 0,
            max_stack: 1,
            max_regs: 1,
            init_scope_depth: 0,
            max_scope_depth: 1,
            code: vec![0x47],
            exceptions: vec![],
            traits: vec![crate::abc::Trait {
                name,
                attrs: 0,
                metadata: vec![],
                data: TraitData::Function { slot_id: 1, method: bad_method },
            }],
        });
        abc.body_of = vec![Some(0)];
        let bytes = abc.to_bytes();
        let parsed = crate::abc::Abc::parse(&bytes).unwrap();
        assert_eq!(parsed.bodies[0].traits[0].method(), Some(bad_method));

        let swf = swf_with(vec![Tag::new(code::DO_ABC, bytes)]);
        let parsed_incomplete = compare_incomplete(&swf, &swf);
        assert!(!parsed_incomplete.incomplete.is_empty(), "{parsed_incomplete:#?}");
        assert!(!parsed_incomplete.has_differences(), "{parsed_incomplete:#?}");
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

    #[test]
    #[should_panic(expected = "Owned InputView")]
    fn collect_pair_views_carry_side_keys_and_refuse_into_parsed_abc_tags() {
        let mut abc = Vec::new();
        abc.extend_from_slice(&16u16.to_le_bytes());
        abc.extend_from_slice(&46u16.to_le_bytes());
        abc.extend_from_slice(&[1, 1, 1, 0, 0, 0, 0, 0, 0, 0]);
        let old = swf_with(vec![Tag::new(code::DO_ABC, abc.clone())]);
        let new = swf_with(vec![Tag::new(code::DO_ABC, abc)]);
        let pair = collect_pair(InputId(0), &old, InputId(1), &new, false);
        assert_eq!(pair.old.identity().key, "old");
        assert_eq!(pair.new.identity().key, "new");
        assert_eq!(pair.dedup.old_unique_of_ordinal, vec![Some(0)]);
        assert_eq!(pair.dedup.new_unique_of_ordinal, vec![Some(0)]);
        let _ = pair.old.into_parsed_abc_tags();
    }
}
