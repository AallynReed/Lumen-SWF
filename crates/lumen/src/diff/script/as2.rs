//! AS1/2 script diffing.
//!
//! AS1/2 has no class pack: each action block is its own unit, keyed by export path, and the
//! view is the rendered action list rather than a method body. The verdict rules are shared
//! with AS3 through `compare_unit`.

use super::*;

pub(super) fn diff_as2(
    old: &Swf,
    new: &Swf,
    id_map: &IdMap,
    opts: &DiffOptions,
    parallel: bool,
    report: &mut DiffReport,
) {
    let (a, b) = join(
        parallel,
        || script_index::as2_index(old, Side::Old, id_map, opts.deobfuscate, opts.show_non_semantic),
        || script_index::as2_index(new, Side::New, id_map, opts.deobfuscate, opts.show_non_semantic),
    );
    let fingerprint = |entry: &As2Entry, swf: &Swf| {
        let actions = entry.source.actions_with(swf, opts.deobfuscate);
        let mut f = ScriptFingerprint::default();
        as2_fingerprint(&actions, &mut f.opcodes, &mut f.constants);
        let lines = format_as2_pcode(&actions, false, as2_record(swf, entry));
        if !lines.is_empty() {
            let mut bytes = Vec::new();
            let mut out = CanonEncoder::new(&mut bytes, 7);
            if let Some(header) = &entry.source.header {
                out.byte(1);
                out.text(header);
            } else {
                out.byte(0);
            }
            out.u64(lines.len() as u64);
            for line in lines {
                out.text(&line);
            }
            f.exact = Some(bytes);
        }
        f
    };
    let pairs = align::align(
        &a,
        &b,
        opts.rename_threshold_bps,
        parallel,
        |_, entry| fingerprint(entry, old),
        |_, entry| fingerprint(entry, new),
        |a, b| a.kind == b.kind,
    );
    let old_names: OnceLock<Names> = OnceLock::new();
    let new_names: OnceLock<Names> = OnceLock::new();
    let old_fields: OnceLock<Uninitialized> = OnceLock::new();
    let new_fields: OnceLock<Uninitialized> = OnceLock::new();

    let active: Vec<_> = pairs
        .into_iter()
        .filter(|pair| {
            let (old_key, new_key) = pair.keys();
            if !old_key.into_iter().chain(new_key).any(|key| matches_filter(opts, &key.display())) {
                return false;
            }
            let (ae, be) = (old_key.map(|key| &a[key]), new_key.map(|key| &b[key]));
            !(matches!(pair, Pair::Same(_)) && ae.zip(be).is_some_and(|(x, y)| x.digest == y.digest))
        })
        .collect();

    struct As2Outcome {
        diff: Option<ScriptDiff>,
        non_semantic_suppressed: usize,
        fallback_to_pcode: usize,
    }

    let process = |pair: Pair<'_, script_index::As2Key>| -> As2Outcome {
        let (old_key, new_key) = pair.keys();
        let (ae, be) = (old_key.map(|key| &a[key]), new_key.map(|key| &b[key]));
        let mut a_unit = ae.map(|entry| as2_unit(old, entry, &old_names, &old_fields, opts));
        let mut b_unit = be.map(|entry| as2_unit(new, entry, &new_names, &new_fields, opts));
        let raw_differs = ae.zip(be).is_some_and(|(a, b)| a.digest != b.digest);
        // Keep strict/non-semantic raw presentation consistent with the raw digest: if two
        // records have distinct raw bytes (for example dead bytes inside an unreachable gap) yet
        // formatted to identical p-code lines, emit the raw digests so strict Pcode and
        // `show_non_semantic` never silently fold or produce empty hunks.
        if raw_differs && (opts.script_mode == ScriptMode::Pcode || opts.show_non_semantic) {
            if let (Some((ae, au)), Some((be, bu))) =
                (ae.zip(a_unit.as_mut()), be.zip(b_unit.as_mut()))
            {
                if au.code.raw == bu.code.raw {
                    au.code
                        .raw
                        .push(format!("; raw action bytes digest {}", hex_bytes(&ae.digest)));
                    bu.code
                        .raw
                        .push(format!("; raw action bytes digest {}", hex_bytes(&be.digest)));
                }
            }
        }
        let a_ref = a_unit.as_ref().map(UnitOwned::as_unit);
        let b_ref = b_unit.as_ref().map(UnitOwned::as_unit);
        let mut non_semantic_suppressed = 0usize;
        let mut fallback_to_pcode = 0usize;
        let body = BodyChange {
            raw: raw_differs,
            normalized: None,
            metadata_drift: false,
        };
        let units: Vec<_> =
            compare_unit(a_ref.as_ref(), b_ref.as_ref(), body, opts, &mut non_semantic_suppressed, &mut fallback_to_pcode)
                .into_iter()
                .collect();
        let key = new_key.or(old_key).expect("aligned script key").display();
        let change = match pair {
            Pair::Same(_) if units.is_empty() => {
                return As2Outcome {
                    diff: None,
                    non_semantic_suppressed,
                    fallback_to_pcode,
                };
            }
            Pair::Same(_) => ScriptChange::Modified {
                structure: Vec::new(),
                units,
            },
            Pair::Renamed(ak, _, similarity_bps) => ScriptChange::Renamed {
                old_key: ak.display(),
                new_key: key.clone(),
                similarity_bps,
                structure: Vec::new(),
                units,
            },
            Pair::Added(_) => ScriptChange::Added {
                hunks: unit_hunks(units).collect(),
            },
            Pair::Removed(_) => ScriptChange::Removed {
                hunks: unit_hunks(units).collect(),
            },
        };
        As2Outcome {
            diff: Some(ScriptDiff {
                key,
                language: ScriptLanguage::As2,
                change,
                // AS2 frame events live in the timeline, not in `addFrameScript` calls.
                frame_event_shifts: Vec::new(),
            }),
            non_semantic_suppressed,
            fallback_to_pcode,
        }
    };

    let outcomes: Vec<As2Outcome> = if parallel && active.len() > 1 {
        active.into_par_iter().map(process).collect()
    } else {
        active.into_iter().map(process).collect()
    };

    for out in outcomes {
        report.summary.non_semantic_suppressed += out.non_semantic_suppressed;
        report.summary.fallback_to_pcode += out.fallback_to_pcode;
        if let Some(sd) = out.diff {
            // AS2 frame events live in the timeline, not in `addFrameScript` calls, so
            // there is never anything to pair.
            record(sd.key, sd.language, sd.change, Vec::new(), report);
        }
    }
}

pub(super) fn as2_record<'a>(swf: &'a Swf, entry: &As2Entry) -> Option<(usize, &'a [u8])> {
    let source = &entry.source;
    let tag = swf.tag(&source.tag)?;
    let bytes = tag.body.get(source.start..source.end.min(tag.body.len()))?;
    Some((source.start, bytes))
}

pub(super) fn as2_unit(
    swf: &Swf,
    entry: &As2Entry,
    names_cell: &OnceLock<Names>,
    fields: &OnceLock<Uninitialized>,
    opts: &DiffOptions,
) -> UnitOwned {
    let source = &entry.source;
    let actions = source.actions_with(swf, opts.deobfuscate);
    let record = as2_record(swf, entry);
    let pcode = opts.script_mode == ScriptMode::Pcode;
    let ast = if pcode {
        None
    } else {
        let empty = Uninitialized::default();
        let names = names_cell.get_or_init(|| Names::new(swf));
        let uninit = if decomp::is_class_source(swf, names, source) {
            fields.get_or_init(|| decomp::swf_uninitialized_with(swf, opts.deobfuscate))
        } else {
            &empty
        };
        Some(ast::as2_body(&actions, source, uninit, opts))
    };
    let mut raw = if pcode || opts.show_non_semantic {
        format_as2_pcode(&actions, true, record)
    } else {
        Vec::new()
    };
    if (pcode || opts.show_non_semantic) && !opts.deobfuscate {
        let trailing = trailing_raw_bytes(&actions, record);
        if !trailing.is_empty() {
            append_trailing_bytes(&mut raw, trailing);
        }
    }
    let code = Code {
        raw,
        normalized: if pcode {
            Vec::new()
        } else {
            format_as2_pcode(&actions, false, record)
        },
    };
    UnitOwned {
        name: source.header.as_deref().unwrap_or(&source.export_name).to_owned(),
        signature: source.header.as_deref().unwrap_or_default().to_owned(),
        metadata: String::new(),
        has_body: true,
        allow_this_fold: false,
        code,
        ast,
    }
}

/// Raw bytes in the action record after the last decoded action (for example trailing bytes past
/// `End`), which contribute to the raw digest and must stay visible in strict/expanded raw views.
fn trailing_raw_bytes<'a>(
    actions: &crate::action::ActionList,
    record: Option<(usize, &'a [u8])>,
) -> &'a [u8] {
    let Some((start, raw)) = record else {
        return &[];
    };
    let decoded_end = actions
        .actions
        .iter()
        .filter_map(|a| {
            let rel = usize::try_from(a.file_offset).ok()?.checked_sub(start)?;
            Some(rel.saturating_add(a.total_len() as usize))
        })
        .max()
        .unwrap_or(0);
    raw.get(decoded_end..).unwrap_or(&[])
}

fn append_trailing_bytes(lines: &mut Vec<String>, trailing: &[u8]) {
    lines.push(format!(
        "; trailing bytes after End ({} bytes):",
        trailing.len()
    ));
    for (offset, chunk) in trailing.chunks(16).enumerate() {
        let mut hex = String::with_capacity(chunk.len() * 3);
        for (i, byte) in chunk.iter().enumerate() {
            if i > 0 {
                hex.push(' ');
            }
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        lines.push(format!("; +{:#06x}: {hex}", offset * 16));
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}
