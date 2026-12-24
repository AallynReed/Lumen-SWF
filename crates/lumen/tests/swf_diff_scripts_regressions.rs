#[path = "support/swf_diff.rs"]
mod support;

use lumen::abc::{
    ns_kind, pool, Abc, Class, Exception, Instance, MethodBody, MethodInfo, Script, Trait,
    TraitData, ValueKind,
};
use lumen::diff::{
    diff_swfs, write_stat, write_unified, AbcMetaChange, CodeViewKind, DiffKind, DiffLine,
    DiffOptions, DiffReport, RenderOptions, ScriptChange, ScriptMode, SemanticVerdict,
};
use lumen::export::Kind;
use lumen::io::Writer;
use lumen::tags::code;
use lumen::{Compression, SaveOptions, Swf, Tag};
use support::method;
use support::abc_validate::AbcFixtureDefectKind as Defect;

fn swf(tags: Vec<Tag>) -> Swf {
    support::build_swf(10, 24.0, 1, tags)
}

fn const_trait(abc: &mut Abc, name: &str, value: i32, slot_id: usize) -> Trait {
    // Registers the constant value in the int pool and returns its index.
    let int_index = pool::int_id(abc, value);
    let ns = pool::ns(abc, ns_kind::PACKAGE, "");
    Trait {
        name: pool::qname(abc, ns, name),
        attrs: 0,
        data: TraitData::Const {
            slot_id,
            type_name: 0,
            value: Some(lumen::abc::ValueKind {
                kind: 0x03,
                index: int_index,
            }),
        },
        metadata: vec![],
    }
}

/// A two-class script whose top-level package-namespace consts sit between and after the
/// public class traits, where `pack_traits` leaves them orphaned. `init` holds the shared
/// script initializer; `reorder_method_pool` moves the shared `run` method ahead of the
/// initializers and rewrites every trait reference, shifting method indices without changing
/// any program semantics.
fn multi_class_abc(init_body: &[u8], between: i32, tail: i32, reorder_method_pool: bool) -> Swf {
    multi_class_abc_layout(init_body, between, tail, reorder_method_pool, 0, false)
}

fn multi_class_abc_slots(
    init_body: &[u8],
    between: i32,
    tail: i32,
    reorder_method_pool: bool,
    between_slot: usize,
) -> Swf {
    multi_class_abc_layout(
        init_body,
        between,
        tail,
        reorder_method_pool,
        between_slot,
        false,
    )
}

fn multi_class_abc_layout(
    init_body: &[u8],
    between: i32,
    tail: i32,
    reorder_method_pool: bool,
    between_slot: usize,
    swap_class_traits: bool,
) -> Swf {
    let mut abc = Abc::empty();
    let (script_init, cinit, iinit, run) = if reorder_method_pool {
        let run = method(&mut abc, &[0x24, 7, 0x48]);
        let script_init = method(&mut abc, init_body);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        (script_init, cinit, iinit, run)
    } else {
        let script_init = method(&mut abc, init_body);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let run = method(&mut abc, &[0x24, 7, 0x48]);
        (script_init, cinit, iinit, run)
    };
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let c1 = pool::qname(&mut abc, package, "First");
    let c2 = pool::qname(&mut abc, package, "Second");
    let run_name = pool::qname(&mut abc, package, "run");
    for class_name in [c1, c2] {
        abc.instances.push(Instance {
            name: class_name,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![Trait {
                name: run_name,
                attrs: 0,
                data: TraitData::Method {
                    disp_id: 0,
                    method: run,
                },
                metadata: vec![],
            }],
        });
    }
    // One script holds both class traits; the consts between and after them are the
    // orphaned top-level ones under test. Swapping the two class traits only reorders their
    // automatic class slots; their values and the orphaned consts stay attached identically.
    let before = const_trait(&mut abc, "Before", 1, 0);
    let between = const_trait(&mut abc, "Between", between, between_slot);
    let tail = const_trait(&mut abc, "Tail", tail, 0);
    let first_class = Trait {
        name: c1,
        attrs: 0,
        data: TraitData::Class {
            slot_id: 0,
            class: 0,
        },
        metadata: vec![],
    };
    let second_class = Trait {
        name: c2,
        attrs: 0,
        data: TraitData::Class {
            slot_id: 0,
            class: 1,
        },
        metadata: vec![],
    };
    let traits = if swap_class_traits {
        vec![before, second_class, between, first_class, tail]
    } else {
        vec![before, first_class, between, second_class, tail]
    };
    abc.scripts.push(Script {
        init: script_init,
        traits,
    });
    swf(vec![support::do_abc2_tag_from_abc(0, b"", &abc)])
}

fn scripts() -> DiffOptions {
    DiffOptions {
        kinds: [DiffKind::Export(Kind::Scripts)].into(),
        ..Default::default()
    }
}

// -- Top-level slot/const ownership and reorder stability -----------------------------------

#[test]
fn top_level_consts_between_public_classes_are_seen_once() {
    let old = multi_class_abc(&[0x47], 1, 2, false);
    let new = multi_class_abc(&[0x47], 3, 2, false);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    // The const's changed default surfaces exactly once, in the structure of the trailing
    // pack entry (its key carries the "<script initializer>" pack name).
    let between: Vec<_> = report
        .scripts
        .iter()
        .flat_map(|s| match &s.change {
            ScriptChange::Modified { structure, .. } => structure
                .iter()
                .filter(|f| f.field.contains("Between"))
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(between.len(), 1, "{report:#?}");
    assert!(
        between[0].old.contains("Integer(1)") && between[0].new.contains("Integer(3)"),
        "{between:?}"
    );
    assert_eq!(report.summary.modified, 1, "{report:#?}");
}

#[test]
fn shared_script_initializer_changes_are_attributed_once() {
    let old = multi_class_abc(&[0x24, 7, 0x48], 1, 2, false);
    let new = multi_class_abc(&[0x24, 8, 0x48], 1, 2, false);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    // One script-level entry holds the changed initializer; no other entry repeats it.
    let init_units: Vec<_> = report
        .scripts
        .iter()
        .flat_map(|s| match &s.change {
            ScriptChange::Modified { units, .. } => units
                .iter()
                .filter(|u| u.name == "script initializer")
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(init_units.len(), 1, "{report:#?}");
    assert!(
        init_units[0].views.iter().any(|v| !v.hunks.is_empty()),
        "{init_units:#?}"
    );
}

#[test]
fn method_pool_and_const_ordering_changes_are_not_differences() {
    let old = multi_class_abc(&[0x47], 1, 2, false);
    // Same consts, same classes, same method bodies: only the method pool order moves and
    // every trait reference is rewritten to follow its method.
    let reordered = multi_class_abc(&[0x47], 1, 2, true);
    assert_ne!(
        old.timeline.tags[0].body, reordered.timeline.tags[0].body,
        "the method-pool reorder fixture must actually change the ABC bytes"
    );
    let same = diff_swfs(&old, &old, &scripts()).unwrap();
    assert!(!same.has_differences(), "{same:#?}");
    let report = diff_swfs(&old, &reordered, &scripts()).unwrap();
    assert!(!report.has_differences(), "{report:#?}");
    assert!(report.scripts.is_empty(), "{report:#?}");

    // A pure slot reordering (same consts, same values, different class-trait order) stays
    // quiet: only the automatic class slot ids move, and those fold as layout noise.
    let slot_old = multi_class_abc_layout(&[0x47], 1, 2, false, 0, false);
    let slot_reordered = multi_class_abc_layout(&[0x47], 1, 2, false, 0, true);
    assert_ne!(
        slot_old.timeline.tags[0].body, slot_reordered.timeline.tags[0].body,
        "the class-trait reorder fixture must actually change the ABC bytes"
    );
    let same = diff_swfs(&slot_old, &slot_old, &scripts()).unwrap();
    assert!(!same.has_differences(), "{same:#?}");
    for (a, b) in [(&slot_old, &slot_reordered), (&slot_reordered, &slot_old)] {
        let report = diff_swfs(a, b, &scripts()).unwrap();
        assert!(!report.has_differences(), "{report:#?}");
        assert!(report.scripts.is_empty(), "{report:#?}");
    }

    // Changing the const *values* must still be seen; this is a value change, not a slot or
    // method-pool reorder, and is asserted separately.
    let value_old = multi_class_abc(&[0x47], 1, 2, false);
    let values_swapped = multi_class_abc(&[0x47], 2, 1, false);
    let report = diff_swfs(&value_old, &values_swapped, &scripts()).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert_eq!(report.summary.non_semantic_suppressed, 0, "{report:#?}");
    let fields: Vec<String> = report
        .scripts
        .iter()
        .flat_map(|s| match &s.change {
            ScriptChange::Modified { structure, .. } => structure
                .iter()
                .map(|f| format!("{}: {} -> {}", f.field, f.old, f.new))
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(fields.len(), 2, "{report:#?}");
    let (between, tail) = (&fields[0], &fields[1]);
    assert!(
        between.contains("Between")
            && between.contains("= Integer(1)")
            && between.contains("= Integer(2)"),
        "{fields:?}"
    );
    assert!(
        tail.contains("Tail") && tail.contains("= Integer(2)") && tail.contains("= Integer(1)"),
        "{fields:?}"
    );
}

#[test]
fn top_level_slot_changes_are_mirror_symmetric() {
    // A changed top-level slot default stays one Modified entry in both directions, with the
    // old/new sides swapped and no spurious Added/Removed classification.
    let old = multi_class_abc(&[0x47], 1, 2, false);
    let new = multi_class_abc(&[0x47], 3, 2, false);
    let forward = diff_swfs(&old, &new, &scripts()).unwrap();
    let reverse = diff_swfs(&new, &old, &scripts()).unwrap();
    assert_eq!(forward.summary.modified, 1, "{forward:#?}");
    assert_eq!(reverse.summary.modified, 1, "{reverse:#?}");
    for report in [&forward, &reverse] {
        assert_eq!(
            (report.summary.added, report.summary.removed),
            (0, 0),
            "{report:#?}"
        );
    }

    let between_fields = |report: &DiffReport| -> Vec<(String, String, String)> {
        report
            .scripts
            .iter()
            .flat_map(|script| match &script.change {
                ScriptChange::Modified { structure, .. } => structure
                    .iter()
                    .filter(|f| f.field.contains("Between"))
                    .map(|f| (f.field.clone(), f.old.clone(), f.new.clone()))
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect()
    };
    let forward_fields = between_fields(&forward);
    assert_eq!(forward_fields.len(), 1, "{forward:#?}");
    assert!(
        forward_fields[0].1.contains("Integer(1)") && forward_fields[0].2.contains("Integer(3)"),
        "{forward_fields:?}"
    );
    let reverse_fields = between_fields(&reverse);
    assert_eq!(reverse_fields.len(), 1, "{reverse:#?}");
    assert_eq!(
        reverse_fields[0].1, forward_fields[0].2,
        "reverse old must be forward new"
    );
    assert_eq!(
        reverse_fields[0].2, forward_fields[0].1,
        "reverse new must be forward old"
    );

    // The slot id itself (verbatim under raw p-code) mirrors the same way.
    let strict = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let old = multi_class_abc_slots(&[0x47], 1, 2, false, 0);
    let new = multi_class_abc_slots(&[0x47], 1, 2, false, 1);
    let forward = diff_swfs(&old, &new, &strict).unwrap();
    let reverse = diff_swfs(&new, &old, &strict).unwrap();
    for report in [&forward, &reverse] {
        assert_eq!(
            (
                report.summary.added,
                report.summary.removed,
                report.summary.modified
            ),
            (0, 0, 1),
            "{report:#?}"
        );
    }
    let forward_fields = between_fields(&forward);
    assert_eq!(forward_fields.len(), 1, "{forward:#?}");
    assert!(
        forward_fields[0].1.contains("[slot 0]") && forward_fields[0].2.contains("[slot 1]"),
        "{forward_fields:?}"
    );
    let reverse_fields = between_fields(&reverse);
    assert_eq!(reverse_fields.len(), 1, "{reverse:#?}");
    assert_eq!(
        reverse_fields[0].1, forward_fields[0].2,
        "reverse old must be forward new"
    );
    assert_eq!(
        reverse_fields[0].2, forward_fields[0].1,
        "reverse new must be forward old"
    );
}

// -- Explicit incompleteness and raw-ABC fallback -------------------------------------------

/// A DoABC2 tag whose payload is not a parsable ABC. The deliberate corruption is declared
/// explicitly so validation still rejects it and catches any extra accidental damage.
fn broken_abc(payload: &[u8]) -> Tag {
    support::do_abc2_tag_with_defects(
        0,
        b"",
        payload,
        "deliberately unparsable ABC fixture",
        &[Defect::Malformed],
    )
}

#[test]
fn unparsable_abcs_report_incomplete_and_compare_raw_bytes() {
    let old = swf(vec![broken_abc(b"\xde\xad\xbe\xef")]);
    let new = swf(vec![broken_abc(b"\x00\x01\x02\x03\x04")]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        report.scripts.len(),
        0,
        "nothing indexed from an unparsable ABC: {report:#?}"
    );
    assert_eq!(report.incomplete.len(), 1, "{report:#?}");
    let entry = &report.incomplete[0];
    assert_eq!(entry.side, "both", "{entry:?}");
    assert_eq!(entry.location, "[0]", "{entry:?}");
    assert!(entry.reason.contains("failed to parse"), "{entry:?}");
    assert_eq!(
        entry.raw_bytes_differ,
        Some(true),
        "different payloads must count as a difference: {entry:?}"
    );
    assert!(report.has_differences(), "{report:#?}");
    // The warnings carry the inventory's parse diagnostics ("unexpected end of data" at the
    // Abc location).
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("unexpected end of data")),
        "{report:#?}"
    );

    // The unified render names the section and the stat line counts the entry.
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("[incomplete]"), "{text}");
    assert!(
        text.contains("failed to parse") && text.contains("raw bytes differ"),
        "the line keeps the parse reason and reports the byte difference: {text}"
    );
    let mut stat = Vec::new();
    write_stat(&report, &mut stat, &RenderOptions::default()).unwrap();
    assert!(String::from_utf8(stat).unwrap().contains("# Incomplete: 1"));
}

#[test]
fn identical_unparsable_abcs_remain_incomplete_without_byte_changes() {
    let old = swf(vec![broken_abc(b"\xde\xad\xbe\xef")]);
    let report = diff_swfs(&old, &old, &scripts()).unwrap();
    assert_eq!(report.incomplete.len(), 1, "{report:#?}");
    assert_eq!(
        report.incomplete[0].raw_bytes_differ,
        Some(false),
        "{report:#?}"
    );
    assert!(
        !report.has_differences(),
        "identical bytes are not a difference: {report:#?}"
    );
}

#[test]
fn one_sided_parse_failure_reports_the_failing_side() {
    let old = multi_class_abc(&[0x47], 1, 2, false);
    let new = swf(vec![broken_abc(b"\xde\xad\xbe\xef")]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(report.incomplete.len(), 1, "{report:#?}");
    assert_eq!(report.incomplete[0].side, "new", "{report:#?}");
    assert_eq!(
        report.incomplete[0].raw_bytes_differ, None,
        "only one side carries bytes: {report:#?}"
    );
    assert!(report.has_differences(), "{report:#?}");
    // The two classes, the shared initializer, and the three top-level consts (one pack
    // entry each) are removed: nothing is silently dropped when the new side fails to parse.
    assert_eq!(report.summary.removed, 3, "{report:#?}");
    assert!(
        report
            .scripts
            .iter()
            .any(|script| script.key == "demo.First"),
        "{report:#?}"
    );
    assert!(
        report
            .scripts
            .iter()
            .any(|script| script.key == "demo.Second"),
        "{report:#?}"
    );
    assert!(
        report
            .scripts
            .iter()
            .any(|script| script.key.contains("script initializer")),
        "{report:#?}"
    );
}

#[test]
fn one_sided_parse_failure_is_mirror_symmetric() {
    let valid = multi_class_abc(&[0x47], 1, 2, false);
    let broken = swf(vec![broken_abc(b"\xde\xad\xbe\xef")]);
    let forward = diff_swfs(&valid, &broken, &scripts()).unwrap();
    let reverse = diff_swfs(&broken, &valid, &scripts()).unwrap();

    // The failure is pinned to the broken side, whichever direction it sits on.
    assert_eq!(forward.incomplete.len(), 1, "{forward:#?}");
    assert_eq!(reverse.incomplete.len(), 1, "{reverse:#?}");
    assert_eq!(forward.incomplete[0].side, "new", "{forward:#?}");
    assert_eq!(reverse.incomplete[0].side, "old", "{reverse:#?}");
    assert_eq!(
        forward.incomplete[0].location,
        reverse.incomplete[0].location
    );
    assert!(
        forward.incomplete[0].reason.contains("failed to parse"),
        "{forward:#?}"
    );
    assert!(
        reverse.incomplete[0].reason.contains("failed to parse"),
        "{reverse:#?}"
    );
    assert_eq!(
        forward.incomplete[0].raw_bytes_differ, None,
        "one side carries no bytes"
    );
    assert_eq!(
        reverse.incomplete[0].raw_bytes_differ, None,
        "one side carries no bytes"
    );
    assert!(!forward.is_complete() && !reverse.is_complete());

    // Everything indexed from the valid side is Removed forward and Added in reverse.
    assert!(
        forward
            .scripts
            .iter()
            .all(|s| matches!(s.change, ScriptChange::Removed { .. })),
        "{forward:#?}"
    );
    assert!(
        reverse
            .scripts
            .iter()
            .all(|s| matches!(s.change, ScriptChange::Added { .. })),
        "{reverse:#?}"
    );
    let removed: Vec<&str> = forward.scripts.iter().map(|s| s.key.as_str()).collect();
    let added: Vec<&str> = reverse.scripts.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(
        removed, added,
        "the mirrored direction must cover the same keys"
    );
    assert_eq!(removed.len(), 3, "{forward:#?}");
    assert_eq!(forward.summary.removed, reverse.summary.added);
    assert_eq!(forward.summary.removed, 3);
    for report in [&forward, &reverse] {
        assert_eq!(report.summary.modified, 0, "{report:#?}");
        assert!(report.has_differences(), "{report:#?}");
    }
    assert_eq!((forward.summary.added, reverse.summary.removed), (0, 0));
}

#[test]
fn non_script_runs_carry_no_incomplete_entries() {
    let old = swf(vec![broken_abc(b"\xde\xad\xbe\xef")]);
    let new = swf(vec![broken_abc(b"\x00\x01\x02\x03\x04")]);
    let opts = DiffOptions {
        kinds: [DiffKind::Export(Kind::BinaryData)].into(),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(report.incomplete.is_empty(), "{report:#?}");
    assert!(!report.has_differences(), "{report:#?}");
}

#[test]
fn a_parseable_abc_with_untrusted_coverage_is_incomplete() {
    let mut movie = multi_class_abc(&[0x47], 1, 2, false);
    let tag = &mut movie.timeline.tags[0];
    tag.declared_len = Some(tag.body.len() as u32 + 1);
    let report = diff_swfs(&movie, &movie, &scripts()).unwrap();
    assert!(!report.is_complete(), "{report:#?}");
    assert!(!report.has_differences(), "{report:#?}");
    assert_eq!(report.incomplete[0].raw_bytes_differ, Some(false));
    assert!(report.incomplete[0].reason.contains("coverage"));
}

fn outer_raw_bytes(movie: &Swf) -> Vec<u8> {
    movie
        .save(&SaveOptions {
            compression: Compression::None,
            encrypt: false,
        })
        .unwrap()
}

fn valid_outer_movie() -> Swf {
    abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[0x24, 7, 0x48], 0, 2, vec![], |_| {}),
    )
}

fn declared_outer_movie(extra_bytes: u32) -> Swf {
    let valid = valid_outer_movie();
    let mut raw = outer_raw_bytes(&valid);
    let declared = u32::from_le_bytes(raw[4..8].try_into().unwrap()) + extra_bytes;
    raw[4..8].copy_from_slice(&declared.to_le_bytes());
    let movie = Swf::parse(&raw).unwrap();
    assert!(
        movie.warnings.iter().any(|w| w.contains("shorter than its header says")),
        "declared length mismatch must be diagnosed: {:?}", movie.warnings
    );
    movie
}

/// Malformed *outer* SWF raw bytes: truncation leaves the final DoABC2 tag cut off. The report
/// stays explicit about incompleteness, compares the raw tag forensics, pins the failing side,
/// and mirrors when the inputs are swapped.
#[test]
fn truncated_outer_swf_raw_bytes_report_incomplete_raw_side_and_reverse() {
    let valid = valid_outer_movie();
    let valid_raw = outer_raw_bytes(&valid);
    // support::build_swf appends SHOW_FRAME + END after the DoABC2; cutting 5 bytes removes
    // both trailing tags plus one body byte of the DoABC2, so the parser marks it truncated.
    let truncated_a_raw = valid_raw[..valid_raw.len() - 5].to_vec();
    let truncated_b_raw = valid_raw[..valid_raw.len() - 6].to_vec();
    let truncated_a = Swf::parse(&truncated_a_raw).unwrap();
    let truncated_b = Swf::parse(&truncated_b_raw).unwrap();
    assert!(
        truncated_a
            .timeline
            .tags
            .iter()
            .any(|tag| tag.code == code::DO_ABC2 && tag.error.is_some()),
        "truncation must cut into the DoABC2 tag"
    );

    // Two differently truncated raw files: both sides are incomplete at [0], and the raw
    // tag evidence differs (declared length / retained body).
    let forward = diff_swfs(&truncated_a, &truncated_b, &scripts()).unwrap();
    assert_eq!(forward.incomplete.len(), 1, "{forward:#?}");
    assert_eq!(forward.incomplete[0].side, "both", "{forward:#?}");
    assert_eq!(forward.incomplete[0].location, "[0]", "{forward:#?}");
    assert_eq!(forward.incomplete[0].raw_bytes_differ, Some(true), "{forward:#?}");
    assert!(forward.has_differences(), "{forward:#?}");
    assert!(!forward.is_complete(), "{forward:#?}");
    let reverse = diff_swfs(&truncated_b, &truncated_a, &scripts()).unwrap();
    assert_eq!(reverse.incomplete.len(), 1, "{reverse:#?}");
    assert_eq!(reverse.incomplete[0].side, "both", "{reverse:#?}");
    assert_eq!(reverse.incomplete[0].raw_bytes_differ, Some(true), "{reverse:#?}");
    assert_eq!(forward.incomplete[0].location, reverse.incomplete[0].location);

    // Identical truncated bytes: still incomplete, but raw bytes are identical so there is
    // no diff verdict.
    let identical = diff_swfs(&truncated_a, &truncated_a, &scripts()).unwrap();
    assert_eq!(identical.incomplete.len(), 1, "{identical:#?}");
    assert_eq!(identical.incomplete[0].side, "both", "{identical:#?}");
    assert_eq!(identical.incomplete[0].raw_bytes_differ, Some(false), "{identical:#?}");
    assert!(!identical.has_differences(), "{identical:#?}");
    assert!(!identical.is_complete(), "{identical:#?}");

    // One-sided truncation: only the broken side is incomplete (raw_bytes_differ None), the
    // retained partial ABC loses its trailing run body (Modified forward, mirrored reverse),
    // and the side flips.
    let forward = diff_swfs(&truncated_a, &valid, &scripts()).unwrap();
    assert_eq!(forward.incomplete.len(), 1, "{forward:#?}");
    assert_eq!(forward.incomplete[0].side, "old", "{forward:#?}");
    assert_eq!(forward.incomplete[0].location, "[0]", "{forward:#?}");
    assert!(forward.incomplete[0].reason.contains("coverage"), "{forward:#?}");
    assert_eq!(forward.incomplete[0].raw_bytes_differ, None, "{forward:#?}");
    assert_eq!(forward.scripts.len(), 1, "{forward:#?}");
    assert_eq!(forward.scripts[0].key, "demo.Example");
    let ScriptChange::Modified { units, .. } = &forward.scripts[0].change else {
        panic!("expected Modified demo.Example: {forward:#?}");
    };
    assert_eq!(units.len(), 1, "{forward:#?}");
    assert_eq!(units[0].name, "static run");
    assert_eq!(
        units[0].verdict,
        SemanticVerdict::Changed { signature: false, metadata: false, body: true },
        "{forward:#?}"
    );
    let forward_lines: Vec<(char, &str)> = units[0].views[0]
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .map(|l| match l {
            DiffLine::Context(t) => (' ', t.as_str()),
            DiffLine::Delete(t) => ('-', t.as_str()),
            DiffLine::Insert(t) => ('+', t.as_str()),
        })
        .collect();
    assert!(forward_lines.contains(&('+', "return 7;")), "{forward_lines:?}");
    assert!(
        forward
            .warnings
            .iter()
            .any(|w| w.starts_with("old SWF:") && w.contains("shorter than its header says")),
        "{forward:#?}"
    );

    let reverse = diff_swfs(&valid, &truncated_a, &scripts()).unwrap();
    assert_eq!(reverse.incomplete.len(), 1, "{reverse:#?}");
    assert_eq!(reverse.incomplete[0].side, "new", "{reverse:#?}");
    assert_eq!(reverse.incomplete[0].location, forward.incomplete[0].location);
    assert_eq!(reverse.incomplete[0].raw_bytes_differ, None, "{reverse:#?}");
    assert!(reverse.incomplete[0].reason.contains("coverage"), "{reverse:#?}");
    assert_eq!(reverse.scripts.len(), 1, "{reverse:#?}");
    assert_eq!(reverse.scripts[0].key, "demo.Example");
    let ScriptChange::Modified { units, .. } = &reverse.scripts[0].change else {
        panic!("expected Modified demo.Example: {reverse:#?}");
    };
    assert_eq!(units.len(), 1, "{reverse:#?}");
    assert_eq!(
        units[0].verdict,
        SemanticVerdict::Changed { signature: false, metadata: false, body: true },
        "{reverse:#?}"
    );
    let reverse_lines: Vec<(char, &str)> = units[0].views[0]
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .map(|l| match l {
            DiffLine::Context(t) => (' ', t.as_str()),
            DiffLine::Delete(t) => ('-', t.as_str()),
            DiffLine::Insert(t) => ('+', t.as_str()),
        })
        .collect();
    assert!(reverse_lines.contains(&('-', "return 7;")), "{reverse_lines:?}");
    assert!(
        reverse
            .warnings
            .iter()
            .any(|w| w.starts_with("new SWF:") && w.contains("shorter than its header says")),
        "{reverse:#?}"
    );
}

/// Malformed outer SWF declared file length: the container reports fewer payload bytes than
/// its header promises, so a parseable ABC is marked coverage-incomplete. The ABC tag bytes
/// themselves stay equal, so two malformed sides have identical raw tag evidence.
#[test]
fn declared_outer_swf_length_reports_incomplete_coverage_side_and_reverse() {
    let valid = valid_outer_movie();
    let malformed = declared_outer_movie(16);

    let forward = diff_swfs(&malformed, &valid, &scripts()).unwrap();
    assert_eq!(forward.incomplete.len(), 1, "{forward:#?}");
    assert_eq!(forward.incomplete[0].side, "old", "{forward:#?}");
    assert_eq!(forward.incomplete[0].location, "[0]", "{forward:#?}");
    assert_eq!(forward.incomplete[0].raw_bytes_differ, None, "{forward:#?}");
    assert!(forward.incomplete[0].reason.contains("coverage"), "{forward:#?}");
    assert!(forward.scripts.is_empty(), "the intact ABC still pairs cleanly: {forward:#?}");
    assert!(forward.has_differences(), "{forward:#?}");
    assert!(!forward.is_complete(), "{forward:#?}");

    let reverse = diff_swfs(&valid, &malformed, &scripts()).unwrap();
    assert_eq!(reverse.incomplete.len(), 1, "{reverse:#?}");
    assert_eq!(reverse.incomplete[0].side, "new", "{reverse:#?}");
    assert_eq!(reverse.incomplete[0].location, forward.incomplete[0].location);
    assert_eq!(reverse.incomplete[0].raw_bytes_differ, None, "{reverse:#?}");
    assert!(reverse.incomplete[0].reason.contains("coverage"), "{reverse:#?}");
    assert!(reverse.scripts.is_empty(), "{reverse:#?}");
    assert!(reverse.has_differences(), "{reverse:#?}");
    assert!(!reverse.is_complete(), "{reverse:#?}");

    // Two differently declared outer sizes still carry the same raw DoABC2 tag bytes.
    let malformed_more = declared_outer_movie(32);
    let both = diff_swfs(&malformed, &malformed_more, &scripts()).unwrap();
    assert_eq!(both.incomplete.len(), 1, "{both:#?}");
    assert_eq!(both.incomplete[0].side, "both", "{both:#?}");
    assert_eq!(both.incomplete[0].location, "[0]", "{both:#?}");
    assert_eq!(both.incomplete[0].raw_bytes_differ, Some(false), "{both:#?}");
    assert!(both.incomplete[0].reason.contains("coverage"), "{both:#?}");
    assert!(both.scripts.is_empty(), "{both:#?}");
    assert!(!both.has_differences(), "{both:#?}");
    assert!(!both.is_complete(), "{both:#?}");
    let both_reverse = diff_swfs(&malformed_more, &malformed, &scripts()).unwrap();
    assert_eq!(
        both_reverse.incomplete[0].raw_bytes_differ,
        Some(false),
        "{both_reverse:#?}"
    );
    assert_eq!(both_reverse.incomplete[0].side, "both", "{both_reverse:#?}");
}

fn nested_abc_movie(cut: usize) -> Swf {
    let clean_inner = valid_outer_movie().timeline.tags[0].clone();
    assert_eq!(clean_inner.code, code::DO_ABC2);
    let mut writer = Writer::new();
    clean_inner.write(&mut writer);
    let inner_bytes = &writer.data[..writer.data.len() - cut];
    let mut sprite_body = 1u16.to_le_bytes().to_vec();
    sprite_body.extend(1u16.to_le_bytes());
    sprite_body.extend_from_slice(inner_bytes);
    if cut == 0 {
        let mut tail = Writer::new();
        Tag::new(code::SHOW_FRAME, vec![]).write(&mut tail);
        Tag::new(code::END, vec![]).write(&mut tail);
        sprite_body.extend_from_slice(&tail.data);
    }
    swf(vec![Tag::new(code::DEFINE_SPRITE, sprite_body)])
}

/// Malformed tag *nested* inside a DefineSprite: the root SWF header and outer sprite tag are
/// intact, yet the nested DoABC2 tag is truncated. Incompleteness is attributed to the nested
/// path, stays one-sided / mirrored on reverse, and raw tag evidence distinguishes cuts.
#[test]
fn nested_truncated_doabc_in_sprite_reports_incomplete_raw_side_and_reverse() {
    let clean = nested_abc_movie(0);
    let damaged_a = nested_abc_movie(5);
    let damaged_b = nested_abc_movie(6);

    // Sanity: the clean fixture indexes its nested ABC script.
    let clean_report = diff_swfs(&clean, &clean, &scripts()).unwrap();
    assert!(clean_report.is_complete(), "{clean_report:#?}");
    assert!(clean_report.scripts.is_empty(), "{clean_report:#?}");

    let forward = diff_swfs(&damaged_a, &clean, &scripts()).unwrap();
    assert_eq!(forward.incomplete.len(), 1, "{forward:#?}");
    assert_eq!(forward.incomplete[0].side, "old", "{forward:#?}");
    assert_eq!(forward.incomplete[0].location, "[0/0]", "{forward:#?}");
    assert_eq!(forward.incomplete[0].raw_bytes_differ, None, "{forward:#?}");
    assert!(forward.incomplete[0].reason.contains("coverage"), "{forward:#?}");
    assert_eq!(forward.scripts.len(), 1, "{forward:#?}");
    assert_eq!(forward.scripts[0].key, "demo.Example");
    let ScriptChange::Modified { units, .. } = &forward.scripts[0].change else {
        panic!("expected Modified demo.Example: {forward:#?}");
    };
    assert_eq!(units.len(), 1, "{forward:#?}");
    assert_eq!(units[0].name, "static run");
    assert_eq!(
        units[0].verdict,
        SemanticVerdict::Changed { signature: false, metadata: false, body: true },
        "{forward:#?}"
    );
    let forward_lines: Vec<(char, &str)> = units[0].views[0]
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .map(|l| match l {
            DiffLine::Context(t) => (' ', t.as_str()),
            DiffLine::Delete(t) => ('-', t.as_str()),
            DiffLine::Insert(t) => ('+', t.as_str()),
        })
        .collect();
    assert!(forward_lines.contains(&('+', "return 7;")), "{forward_lines:?}");
    assert!(
        forward
            .warnings
            .iter()
            .any(|w| w.starts_with("old ") && w.contains("tag truncated")),
        "{forward:#?}"
    );

    let reverse = diff_swfs(&clean, &damaged_a, &scripts()).unwrap();
    assert_eq!(reverse.incomplete.len(), 1, "{reverse:#?}");
    assert_eq!(reverse.incomplete[0].side, "new", "{reverse:#?}");
    assert_eq!(reverse.incomplete[0].location, forward.incomplete[0].location);
    assert_eq!(reverse.incomplete[0].raw_bytes_differ, None, "{reverse:#?}");
    assert_eq!(reverse.scripts.len(), 1, "{reverse:#?}");
    assert_eq!(reverse.scripts[0].key, "demo.Example");
    let ScriptChange::Modified { units, .. } = &reverse.scripts[0].change else {
        panic!("expected Modified demo.Example: {reverse:#?}");
    };
    assert_eq!(units.len(), 1, "{reverse:#?}");
    assert_eq!(
        units[0].verdict,
        SemanticVerdict::Changed { signature: false, metadata: false, body: true },
        "{reverse:#?}"
    );
    let reverse_lines: Vec<(char, &str)> = units[0].views[0]
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .map(|l| match l {
            DiffLine::Context(t) => (' ', t.as_str()),
            DiffLine::Delete(t) => ('-', t.as_str()),
            DiffLine::Insert(t) => ('+', t.as_str()),
        })
        .collect();
    assert!(reverse_lines.contains(&('-', "return 7;")), "{reverse_lines:?}");

    // Two different nested truncations have different raw tag forensics; identical bytes do not.
    let differ = diff_swfs(&damaged_a, &damaged_b, &scripts()).unwrap();
    assert_eq!(differ.incomplete.len(), 1, "{differ:#?}");
    assert_eq!(differ.incomplete[0].side, "both", "{differ:#?}");
    assert_eq!(differ.incomplete[0].location, "[0/0]", "{differ:#?}");
    assert_eq!(differ.incomplete[0].raw_bytes_differ, Some(true), "{differ:#?}");
    assert!(differ.has_differences(), "{differ:#?}");
    let differ_reverse = diff_swfs(&damaged_b, &damaged_a, &scripts()).unwrap();
    assert_eq!(differ_reverse.incomplete[0].raw_bytes_differ, Some(true), "{differ_reverse:#?}");
    assert_eq!(differ_reverse.incomplete[0].side, "both", "{differ_reverse:#?}");

    let identical = diff_swfs(&damaged_a, &damaged_a, &scripts()).unwrap();
    assert_eq!(identical.incomplete.len(), 1, "{identical:#?}");
    assert_eq!(identical.incomplete[0].side, "both", "{identical:#?}");
    assert_eq!(identical.incomplete[0].raw_bytes_differ, Some(false), "{identical:#?}");
    assert!(!identical.has_differences(), "{identical:#?}");
    assert!(!identical.is_complete(), "{identical:#?}");
}

fn single_class_abc(
    class_name: &str,
    param_count: usize,
    code: &[u8],
    init_scope_depth: usize,
    max_scope_depth: usize,
    exceptions: Vec<Exception>,
    mutate_abc: impl FnOnce(&mut Abc),
) -> Abc {
    let mut abc = Abc::empty();
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let cls_qname = pool::qname(&mut abc, package, class_name);
    let run_qname = pool::qname(&mut abc, package, "run");
    let run_str = pool::str_id(&mut abc, "run");
    for idx in 0..4 {
        let is_run = idx == 3;
        abc.methods.push(MethodInfo {
            param_types: if is_run { vec![0; param_count] } else { vec![] },
            return_type: 0,
            name: if is_run { run_str } else { 0 },
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        abc.body_of.push(Some(abc.bodies.len()));
        abc.bodies.push(MethodBody {
            method: idx,
            max_stack: 4,
            max_regs: (param_count + 2).max(4),
            init_scope_depth: if is_run { init_scope_depth } else { 0 },
            max_scope_depth: if is_run { max_scope_depth } else { 2 },
            code: if is_run { code.to_vec() } else { vec![0x47] },
            exceptions: if is_run { exceptions.clone() } else { vec![] },
            traits: vec![],
        });
    }
    abc.instances.push(Instance {
        name: cls_qname,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit: 2,
        traits: vec![],
    });
    abc.classes.push(Class {
        cinit: 1,
        traits: vec![Trait {
            name: run_qname,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: 3,
            },
            metadata: vec![],
        }],
    });
    abc.scripts.push(Script {
        init: 0,
        traits: vec![Trait {
            name: cls_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    mutate_abc(&mut abc);
    abc
}

fn abc_swf(flags: u32, name: &str, abc: &Abc) -> Swf {
    swf(vec![support::do_abc2_tag_from_abc(
        flags,
        name.as_bytes(),
        abc,
    )])
}

/// The same DoABC2 fixture builder for tests whose ABC bytes intentionally violate one
/// declared byte-level invariant. The expected defect kinds are part of the call.
fn abc_swf_with_defects(
    flags: u32,
    name: &str,
    abc: &Abc,
    label: &str,
    expected: &[Defect],
) -> Swf {
    swf(vec![support::do_abc2_tag_with_defects(
        flags,
        name.as_bytes(),
        &abc.to_bytes(),
        label,
        expected,
    )])
}

#[test]
fn pcode_mode_catches_bytecode_differences_suppressed_by_ast_first() {
    let strict_opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let as_opts = DiffOptions {
        script_mode: ScriptMode::As,
        ..scripts()
    };

    // 1) add (0xa0) vs add_i (0xc5): observable semantic difference (dynamic string concat vs
    //    32-bit int add) must be reported in Auto (via NormalizedPcode), As (explanatory hunk),
    //    and Pcode (RawPcode).
    let old_add = abc_swf(
        0,
        "main",
        &single_class_abc(
            "Example",
            2,
            &[0xd1, 0xd2, 0xa0, 0x48],
            0,
            2,
            vec![],
            |_| {},
        ),
    );
    let new_add_i = abc_swf(
        0,
        "main",
        &single_class_abc(
            "Example",
            2,
            &[0xd1, 0xd2, 0xc5, 0x48],
            0,
            2,
            vec![],
            |_| {},
        ),
    );
    let default_report = diff_swfs(&old_add, &new_add_i, &scripts()).unwrap();
    assert_eq!(default_report.summary.modified, 1, "{default_report:#?}");
    assert_eq!(
        default_report.summary.non_semantic_suppressed, 0,
        "{default_report:#?}"
    );
    let ScriptChange::Modified { units, .. } = &default_report.scripts[0].change else {
        panic!("{default_report:#?}");
    };
    assert_eq!(
        units[0].views[0].kind,
        CodeViewKind::NormalizedPcode,
        "{units:#?}"
    );
    assert_no_empty_hunks(&default_report);
    let auto_text = hunk_text(&default_report);
    assert!(
        auto_text.lines().any(|l| l == "- add") && auto_text.lines().any(|l| l == "+ add_i"),
        "{auto_text}"
    );
    let as_report = diff_swfs(&old_add, &new_add_i, &as_opts).unwrap();
    assert_eq!(as_report.summary.modified, 1, "{as_report:#?}");
    assert_no_empty_hunks(&as_report);
    let strict_report = diff_swfs(&old_add, &new_add_i, &strict_opts).unwrap();
    assert_eq!(strict_report.summary.modified, 1, "{strict_report:#?}");
    let ScriptChange::Modified { units, .. } = &strict_report.scripts[0].change else {
        panic!("{strict_report:#?}");
    };
    assert_eq!(units[0].views[0].kind, CodeViewKind::RawPcode, "{units:#?}");
    assert!(!units[0].views[0].hunks.is_empty(), "{units:#?}");

    // 2) +0.0 vs -0.0: observable semantic difference (1/+0.0 == +Inf vs 1/-0.0 == -Inf) must
    //    be reported in Auto (via NormalizedPcode), As (explanatory hunk), and Pcode.
    let mut pos_zero_idx = 0usize;
    let old_pos = single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
        pos_zero_idx = pool::double_id(abc, 0.0_f64);
        abc.bodies[3].code = vec![0x2f, pos_zero_idx as u8, 0x48];
    });
    let new_neg = single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
        let neg_zero_idx = pool::double_id(abc, -0.0_f64);
        abc.bodies[3].code = vec![0x2f, neg_zero_idx as u8, 0x48];
    });
    let old_pos_swf = abc_swf(0, "main", &old_pos);
    let new_neg_swf = abc_swf(0, "main", &new_neg);
    let default_zero = diff_swfs(&old_pos_swf, &new_neg_swf, &scripts()).unwrap();
    assert_eq!(default_zero.summary.modified, 1, "{default_zero:#?}");
    let ScriptChange::Modified { units, .. } = &default_zero.scripts[0].change else {
        panic!("{default_zero:#?}");
    };
    assert_eq!(
        units[0].views[0].kind,
        CodeViewKind::NormalizedPcode,
        "{units:#?}"
    );
    assert_no_empty_hunks(&default_zero);
    let zero_text = hunk_text(&default_zero);
    assert!(
        zero_text.lines().any(|l| l == "- pushdouble 0")
            && zero_text.lines().any(|l| l == "+ pushdouble -0.0"),
        "{zero_text}"
    );
    let as_zero = diff_swfs(&old_pos_swf, &new_neg_swf, &as_opts).unwrap();
    assert_eq!(as_zero.summary.modified, 1, "{as_zero:#?}");
    assert_no_empty_hunks(&as_zero);
    let strict_zero = diff_swfs(&old_pos_swf, &new_neg_swf, &strict_opts).unwrap();
    assert_eq!(strict_zero.summary.modified, 1, "{strict_zero:#?}");
    let ScriptChange::Modified { units, .. } = &strict_zero.scripts[0].change else {
        panic!("{strict_zero:#?}");
    };
    assert_eq!(units[0].views[0].kind, CodeViewKind::RawPcode, "{units:#?}");

    // 3) coerce_a (0x82) erased in AST: remains non-semantic in Auto/As and surfaces in Pcode.
    let old_no_coerce = abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[0x24, 0x07, 0x48], 0, 2, vec![], |_| {}),
    );
    let new_coerce = abc_swf(
        0,
        "main",
        &single_class_abc(
            "Example",
            0,
            &[0x24, 0x07, 0x82, 0x48],
            0,
            2,
            vec![],
            |_| {},
        ),
    );
    let default_coerce = diff_swfs(&old_no_coerce, &new_coerce, &scripts()).unwrap();
    assert!(!default_coerce.has_differences(), "{default_coerce:#?}");
    assert_eq!(default_coerce.summary.non_semantic_suppressed, 1);
    let strict_coerce = diff_swfs(&old_no_coerce, &new_coerce, &strict_opts).unwrap();
    assert_eq!(strict_coerce.summary.modified, 1, "{strict_coerce:#?}");
    let ScriptChange::Modified { units, .. } = &strict_coerce.scripts[0].change else {
        panic!("{strict_coerce:#?}");
    };
    assert_eq!(units[0].views[0].kind, CodeViewKind::RawPcode, "{units:#?}");
}

#[test]
fn orphaned_top_level_function_and_helper_class_traits_are_reported() {
    let make_swf = |fn_val: u8, helper_val: u8| {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let run = method(&mut abc, &[0x24, 7, 0x48]);
        let helper_fn = method(&mut abc, &[0x24, fn_val, 0x48]);
        let helper_cls_m = method(&mut abc, &[0x24, helper_val, 0x48]);
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let priv_ns = pool::ns(&mut abc, ns_kind::PRIVATE, "demo:internal");
        let c1 = pool::qname(&mut abc, pkg, "First");
        let c2 = pool::qname(&mut abc, pkg, "Second");
        let helper_cls_name = pool::qname(&mut abc, priv_ns, "HelperClass");
        let helper_fn_name = pool::qname(&mut abc, priv_ns, "helperFn");
        let run_name = pool::qname(&mut abc, pkg, "run");
        for (cname, m) in [(c1, run), (c2, run), (helper_cls_name, helper_cls_m)] {
            abc.instances.push(Instance {
                name: cname,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![],
                iinit,
                traits: vec![],
            });
            abc.classes.push(Class {
                cinit,
                traits: vec![Trait {
                    name: run_name,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: m,
                    },
                    metadata: vec![],
                }],
            });
        }
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![
                Trait {
                    name: c1,
                    attrs: 0,
                    data: TraitData::Class {
                        slot_id: 0,
                        class: 0,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: helper_fn_name,
                    attrs: 0,
                    data: TraitData::Function {
                        slot_id: 0,
                        method: helper_fn,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: helper_cls_name,
                    attrs: 0,
                    data: TraitData::Class {
                        slot_id: 0,
                        class: 2,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: c2,
                    attrs: 0,
                    data: TraitData::Class {
                        slot_id: 0,
                        class: 1,
                    },
                    metadata: vec![],
                },
            ],
        });
        abc_swf(0, "multi", &abc)
    };

    let base = make_swf(1, 10);
    let fn_changed = make_swf(2, 10);
    let fn_report = diff_swfs(&base, &fn_changed, &scripts()).unwrap();
    assert_eq!(fn_report.summary.modified, 1, "{fn_report:#?}");

    let cls_changed = make_swf(1, 20);
    let cls_report = diff_swfs(&base, &cls_changed, &scripts()).unwrap();
    assert_eq!(cls_report.summary.modified, 1, "{cls_report:#?}");
}

#[test]
fn scope_depth_changes_fold_as_layout_noise_but_pcode_keeps_them_visible() {
    let old = abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[0x24, 0x07, 0x48], 0, 2, vec![], |_| {}),
    );
    let new_init = abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[0x24, 0x07, 0x48], 1, 2, vec![], |_| {}),
    );
    let new_max = abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[0x24, 0x07, 0x48], 0, 4, vec![], |_| {}),
    );
    for (label, rhs) in [
        ("init_scope_depth", &new_init),
        ("max_scope_depth", &new_max),
    ] {
        // Auto/As treat scope-depth-only metadata as layout noise: suppressed, no entry.
        let auto = diff_swfs(&old, rhs, &scripts()).unwrap();
        assert!(auto.scripts.is_empty(), "{label} auto: {auto:#?}");
        assert_eq!(auto.summary.modified, 0, "{label} auto: {auto:#?}");
        assert_eq!(auto.summary.non_semantic_suppressed, 1, "{label} auto: {auto:#?}");

        // Strict p-code keeps the scope metadata in the body view and renders the change.
        let pcode = DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        };
        let report = diff_swfs(&old, rhs, &pcode).unwrap();
        assert_eq!(report.summary.modified, 1, "{label}: {report:#?}");
        assert_eq!(report.scripts.len(), 1, "{label}: {report:#?}");
        assert_eq!(report.scripts[0].key, "demo.Example", "{label}: {report:#?}");
        let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
            panic!("{label}: expected Modified demo.Example: {report:#?}");
        };
        assert!(structure.is_empty(), "{label}: {structure:#?}");
        assert_eq!(units.len(), 1, "{label}: {units:#?}");
        assert_eq!(units[0].name, "static run", "{label}: {units:#?}");
        assert_eq!(
            units[0].verdict,
            SemanticVerdict::Changed { signature: false, metadata: false, body: true },
            "{label}: {report:#?}"
        );
        assert_eq!(units[0].views.len(), 1, "{label}: {units:#?}");
        assert_eq!(units[0].views[0].kind, CodeViewKind::RawPcode, "{label}: {units:#?}");
        let lines: Vec<String> = units[0].views[0]
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter_map(|l| match l {
                DiffLine::Delete(t) | DiffLine::Insert(t) => Some(t.clone()),
                DiffLine::Context(_) => None,
            })
            .collect();
        assert!(
            lines.iter().any(|l| l.contains("scope init=0 max=2"))
                && lines.iter().any(|l| {
                    if label == "init_scope_depth" {
                        l.contains("scope init=1 max=2")
                    } else {
                        l.contains("scope init=0 max=4")
                    }
                }),
            "{label}: raw p-code must show the changed scope metadata: {lines:?}"
        );
        assert_no_empty_hunks(&report);
    }
}

#[test]
fn pushstring_zero_null_and_empty_string_are_distinct() {
    let old = abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[0x2c, 0x00, 0x48], 0, 2, vec![], |_| {}),
    );
    let new_abc = single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
        let empty = pool::str_id(abc, "");
        abc.bodies[3].code = vec![0x2c, empty as u8, 0x48];
    });
    let new = abc_swf(0, "main", &new_abc);
    // The shared decompiler prints both operands as "", so default semantic mode catches the
    // observable pushstring difference and renders the normalized p-code fallback hunk.
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(
        text.contains("-pushstring null") && text.contains("+pushstring \"\""),
        "{text}"
    );

    // P-code mode also distinguishes pushstring null from pushstring "".
    let pcode_opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let report = diff_swfs(&old, &new, &pcode_opts).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    let mut pcode_text = Vec::new();
    write_unified(&report, &mut pcode_text, &RenderOptions::default()).unwrap();
    let pcode_text = String::from_utf8(pcode_text).unwrap();
    assert!(
        pcode_text.contains("pushstring null") && pcode_text.contains("pushstring \"\""),
        "{pcode_text}"
    );
}

#[test]
fn d1_non_boundary_inclusive_exception_shift_is_suppressed() {
    let code = &[0x24, 0x01, 0x24, 0x02, 0xa0, 0x48];
    let old = abc_swf_with_defects(
        0,
        "main",
        &single_class_abc(
            "Example",
            0,
            code,
            0,
            2,
            vec![Exception {
                start: 0,
                end: 3, // inside 2-byte `pushbyte 2` at offset 2..4
                target: 5,
                type_name: 0,
                var_name: 0,
            }],
            |_| {},
        ),
        "non-boundary exception end fixture",
        &[Defect::ExceptionRange],
    );
    let new = abc_swf(
        0,
        "main",
        &single_class_abc(
            "Example",
            0,
            code,
            0,
            2,
            vec![Exception {
                start: 0,
                end: 4, // snaps to the same boundary
                target: 5,
                type_name: 0,
                var_name: 0,
            }],
            |_| {},
        ),
    );
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(!report.has_differences(), "{report:#?}");
}

#[test]
fn callstatic_helper_edit_does_not_dirty_caller() {
    let make_swf = |helper_val: u8, insert_unused_before_helper: bool| {
        let mut abc = Abc::empty();
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let cls = pool::qname(&mut abc, pkg, "Example");
        let caller_name = pool::qname(&mut abc, pkg, "caller");
        let helper_name = pool::qname(&mut abc, pkg, "helper");

        let init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        if insert_unused_before_helper {
            let _ = method(&mut abc, &[0x47]);
        }
        let helper = method(&mut abc, &[0x24, helper_val, 0x48]);
        abc.methods[helper].name = pool::str_id(&mut abc, "helper");
        let caller = method(&mut abc, &[0xd0, 0x44, helper as u8, 0x00, 0x48]);
        abc.methods[caller].name = pool::str_id(&mut abc, "caller");

        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![
                Trait {
                    name: caller_name,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: caller,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: helper_name,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: helper,
                    },
                    metadata: vec![],
                },
            ],
        });
        abc.scripts.push(Script {
            init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class {
                    slot_id: 0,
                    class: 0,
                },
                metadata: vec![],
            }],
        });
        abc_swf(0, "main", &abc)
    };

    let old = make_swf(1, false);
    let new_edited = make_swf(2, false);
    let report = diff_swfs(&old, &new_edited, &scripts()).unwrap();
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("{report:#?}");
    };
    assert_eq!(
        units.len(),
        1,
        "only helper should be dirty, not caller: {units:#?}"
    );
    assert!(units[0].name.contains("helper"), "{units:#?}");

    // Shifting method index without changing helper body keeps both clean.
    let reindexed = make_swf(1, true);
    let reindexed_report = diff_swfs(&old, &reindexed, &scripts()).unwrap();
    assert!(!reindexed_report.has_differences(), "{reindexed_report:#?}");
}

#[test]
fn abc_meta_reports_lazy_initialize_version_and_entry_point() {
    let old_abc = single_class_abc("MainA", 0, &[0x47], 0, 2, vec![], |_| {});
    let new_abc = single_class_abc("MainB", 0, &[0x47], 0, 2, vec![], |abc| {
        abc.minor = 17;
        abc.major = 47;
    });
    let old = abc_swf(1, "main", &old_abc);
    let new = abc_swf(0, "main", &new_abc);

    let opts = DiffOptions {
        kinds: [DiffKind::Abc].into(),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert_eq!(report.abc.len(), 1, "{report:#?}");
    let AbcMetaChange::Modified { details } = &report.abc[0].change else {
        panic!("{report:#?}");
    };
    assert!(
        details
            .iter()
            .any(|d| d.field == "flags" && d.old == "LazyInitialize" && d.new == "none"),
        "{details:?}"
    );
    assert!(
        details
            .iter()
            .any(|d| d.field == "version" && d.old == "46.16" && d.new == "47.17"),
        "{details:?}"
    );
    assert!(
        details.iter().any(|d| d.field == "entry_point"
            && d.old.contains("MainA")
            && d.new.contains("MainB")),
        "{details:?}"
    );
}

#[test]
fn explicit_instance_slot_and_const_ids_are_semantic() {
    for is_const in [false, true] {
        let make = |id| {
            let abc = single_class_abc("Example", 0, &[0x47], 0, 2, vec![], |abc| {
                let field = if is_const { const_trait(abc, "field", 7, id) } else { slot_trait(abc, "field", id) };
                abc.instances[0].traits.push(field);
            });
            abc_swf(0, "main", &abc)
        };
        let (old, new) = (make(5), make(6));
        for (direction, a, b) in [("forward", &old, &new), ("reverse", &new, &old)] {
            let report = diff_swfs(a, b, &scripts()).unwrap();
            assert_eq!(report.scripts.len(), 1, "{report:#?}");
            assert_eq!(report.scripts[0].key, "demo.Example", "{report:#?}");
            let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
                panic!("expected Modified demo.Example: {report:#?}");
            };
            assert!(units.is_empty(), "the run body did not change: {units:#?}");
            assert_eq!(structure.len(), 1, "{structure:#?}");
            let expected_field = if is_const {
                "trait field (const)"
            } else {
                "trait field (slot)"
            };
            assert_eq!(structure[0].field, expected_field, "{structure:#?}");
            let (old_slot, new_slot) = if direction == "forward" {
                ("[slot 5]", "[slot 6]")
            } else {
                ("[slot 6]", "[slot 5]")
            };
            assert!(
                structure[0].old.contains(old_slot) && structure[0].new.contains(new_slot),
                "{direction}: explicit slot ids stay semantic: {structure:#?}"
            );
            assert_eq!(report.summary.modified, 1, "{report:#?}");
            assert_eq!(report.summary.non_semantic_suppressed, 0, "{report:#?}");
        }
    }
}

// -- AVM2 structural differences: auto slots, activation bindings, callstatic, scopes ------

//
// These cover the AVM2 interning model rather than any particular container: an automatic
// slot id is a *positional* fact of a trait list, a callstatic target is identified by its
// signature/name rather than its pool index, and bytecode-adjacent state (activation slots,
// the local scope chain) is only trusted while it is provably valid.

fn slot_trait(abc: &mut Abc, name: &str, slot_id: usize) -> Trait {
    let ns = pool::ns(abc, ns_kind::PACKAGE, "");
    Trait {
        name: pool::qname(abc, ns, name),
        attrs: 0,
        data: TraitData::Slot {
            slot_id,
            type_name: 0,
            value: None,
        },
        metadata: vec![],
    }
}

fn function_trait(abc: &mut Abc, name: &str, method: usize, slot_id: usize) -> Trait {
    let ns = pool::ns(abc, ns_kind::PACKAGE, "");
    Trait {
        name: pool::qname(abc, ns, name),
        attrs: 0,
        data: TraitData::Function { slot_id, method },
        metadata: vec![],
    }
}

fn named_method(abc: &mut Abc, name: &str, bytes: &[u8]) -> usize {
    let idx = method(abc, bytes);
    abc.methods[idx].name = pool::str_id(abc, name);
    idx
}

fn abc_tag(flags: u32, name: &str, abc: &Abc) -> Tag {
    support::do_abc2_tag_from_abc(flags, name.as_bytes(), abc)
}

// -- Compiler position metadata drift --------------------------------------------------------
//
// A compiler rebuild stamps `__go_to_definition_help` position markers into trait metadata.
// Only the `pos` value (a line:column string) moves; the program is otherwise identical, so
// the drift must fold into the non-semantic channel in the semantic modes and stay visible
// under `show_non_semantic` and raw p-code. Any other metadata difference stays fully semantic.

/// Appends a `__go_to_definition_help` metadata pool entry to the ABC and attaches it to the
/// class's `run` method trait. `attrs` must gain `trait_attr::METADATA` for the indices to
/// survive a round-trip.
fn attach_position_metadata(abc: &mut Abc, position: &str, extra: Option<(&str, &str)>) {
    use lumen::abc::trait_attr;
    let name_idx = pool::str_id(abc, "__go_to_definition_help");
    let key_idx = pool::str_id(abc, "pos");
    let value_idx = pool::str_id(abc, position);
    let mut metadata = lumen::abc::Metadata {
        name: name_idx,
        keys: vec![key_idx],
        values: vec![value_idx],
    };
    if let Some((key, value)) = extra {
        metadata.keys.push(pool::str_id(abc, key));
        metadata.values.push(pool::str_id(abc, value));
    }
    let index = abc.metadata.len();
    abc.metadata.push(metadata);
    let trait_ = &mut abc.classes[0].traits[0];
    trait_.attrs |= trait_attr::METADATA;
    trait_.metadata.push(index);
}

fn position_movie(position: &str, extra: Option<(&str, &str)>) -> Swf {
    let abc = single_class_abc("Example", 0, &[0x24, 0x07, 0x48], 0, 2, vec![], |abc| {
        attach_position_metadata(abc, position, extra);
    });
    abc_swf(0, "main", &abc)
}

#[test]
fn position_metadata_drift_folds_into_non_semantic() {
    // a) Unit path: the changed position marker sits on a method trait, so the unit's
    //    declaration metadata changes while the body is identical.
    let old = position_movie("12:5", None);
    let new = position_movie("13:9", None);

    let default = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(default.summary.modified, 0, "{default:#?}");
    assert_eq!(default.summary.non_semantic_suppressed, 1, "{default:#?}");
    assert!(default.scripts.is_empty(), "{default:#?}");
    assert!(
        !default.has_differences(),
        "default mode must stay silent: {default:#?}"
    );
    let mut stat = Vec::new();
    write_stat(&default, &mut stat, &RenderOptions::default()).unwrap();
    let stat = String::from_utf8(stat).unwrap();
    assert!(stat.contains("1 non-semantic suppressed"), "{stat}");
    assert!(
        !stat.contains("metadata only"),
        "folded drift must not read as metadata only: {stat}"
    );

    let show = DiffOptions {
        show_non_semantic: true,
        ..scripts()
    };
    let forward = diff_swfs(&old, &new, &show).unwrap();
    assert!(forward.has_differences(), "{forward:#?}");
    let ScriptChange::Modified { units, .. } = &forward.scripts[0].change else {
        panic!("{forward:#?}");
    };
    assert_eq!(units.len(), 1, "{forward:#?}");
    assert_eq!(
        units[0].verdict,
        lumen::diff::SemanticVerdict::NonSemantic,
        "{forward:#?}"
    );
    // The metadata line itself carries the drift in the rendered view.
    let text = hunk_text(&forward);
    assert!(
        text.contains("__go_to_definition_help") && text.contains("12:5") && text.contains("13:9"),
        "{text}"
    );

    let reverse = diff_swfs(&new, &old, &show).unwrap();
    assert_eq!(
        reverse.summary.modified, 1,
        "a non-semantic unit still counts as one modified script: {reverse:#?}"
    );
    assert_eq!(reverse.summary.non_semantic_suppressed, 0, "{reverse:#?}");
    let ScriptChange::Modified { units, .. } = &reverse.scripts[0].change else {
        panic!("{reverse:#?}");
    };
    assert_eq!(
        units[0].verdict,
        lumen::diff::SemanticVerdict::NonSemantic,
        "{reverse:#?}"
    );
    let reverse_text = hunk_text(&reverse);
    assert!(
        reverse_text.contains("13:9") && reverse_text.contains("12:5"),
        "{reverse_text}"
    );

    let strict_report = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    assert_eq!(strict_report.summary.modified, 1, "{strict_report:#?}");
    let ScriptChange::Modified { units, .. } = &strict_report.scripts[0].change else {
        panic!("{strict_report:#?}");
    };
    assert!(
        matches!(
            units[0].verdict,
            lumen::diff::SemanticVerdict::Changed {
                metadata: true,
                body: false,
                signature: false
            }
        ),
        "{strict_report:#?}"
    );

    // The default semantic mode keeps the fold: the program text is still equivalent.
    let default_fold = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(!default_fold.has_differences(), "{default_fold:#?}");
    assert_eq!(
        default_fold.summary.non_semantic_suppressed, 1,
        "{default_fold:#?}"
    );

    // Mirror of the default verdict in both directions.
    let reverse_default = diff_swfs(&new, &old, &scripts()).unwrap();
    assert_eq!(reverse_default.summary.modified, 0, "{reverse_default:#?}");
    assert_eq!(
        reverse_default.summary.non_semantic_suppressed, 1,
        "{reverse_default:#?}"
    );
    assert!(!reverse_default.has_differences(), "{reverse_default:#?}");
}

#[test]
fn non_position_metadata_differences_stay_semantic() {
    // A different metadata name, a non-position key value, and an entry add/remove each keep
    // the change fully semantic in every mode.
    let metadata_movie = |name: &str, entries: &[(&str, &str)]| {
        let abc = single_class_abc(
            "Example",
            0,
            &[0x24, 0x07, 0x48],
            0,
            2,
            vec![],
            |abc| {
                use lumen::abc::trait_attr;
                let name_idx = pool::str_id(abc, name);
                let mut keys = Vec::new();
                let mut values = Vec::new();
                for (key, value) in entries {
                    keys.push(pool::str_id(abc, key));
                    values.push(pool::str_id(abc, value));
                }
                abc.metadata.push(lumen::abc::Metadata {
                    name: name_idx,
                    keys,
                    values,
                });
                let trait_ = &mut abc.classes[0].traits[0];
                trait_.attrs |= trait_attr::METADATA;
                trait_.metadata.push(0);
            },
        );
        abc_swf(0, "main", &abc)
    };
    let old = metadata_movie("__go_to_definition_help", &[("pos", "12:5")]);

    let assert_semantic = |old: &Swf, new: &Swf, label: &str| {
        for opts in [
            scripts(),
            DiffOptions {
                show_non_semantic: true,
                ..scripts()
            },
            DiffOptions {
                script_mode: ScriptMode::Pcode,
                ..scripts()
            },
        ] {
            let report = diff_swfs(old, new, &opts).unwrap();
            assert_eq!(
                report.summary.modified, 1,
                "{label}: must stay semantic: {report:#?}"
            );
            assert_eq!(
                report.summary.non_semantic_suppressed, 0,
                "{label}: must not be folded as non-semantic: {report:#?}"
            );
            let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
                panic!("{label}: expected a modified script: {report:#?}");
            };
            assert!(
                units.iter().any(|u| matches!(
                    u.verdict,
                    SemanticVerdict::Changed {
                        metadata: true,
                        body: false,
                        signature: false
                    }
                )),
                "{label}: metadata change must be a semantic unit change: {units:#?}"
            );
        }
    };

    // Different metadata name (`__go_to_definition_help` vs `Other`), same keys and value.
    let other_name = metadata_movie("Other", &[("pos", "12:5")]);
    assert_semantic(&old, &other_name, "name change");

    // Same metadata name and the same key set on both sides, but a non-position key's value
    // differs: identical keys must not let a non-position value fold away.
    let custom_changed = metadata_movie(
        "__go_to_definition_help",
        &[("pos", "12:5"), ("custom", "one")],
    );
    let custom_changed_again = metadata_movie(
        "__go_to_definition_help",
        &[("pos", "12:5"), ("custom", "two")],
    );
    assert_semantic(
        &custom_changed,
        &custom_changed_again,
        "same keys, non-position value change",
    );

    // A key-set change between two positional keys (`pos` -> `pos` + `file`) is still a real
    // metadata shape change even though both keys are in the positional whitelist.
    let key_set_changed = position_movie("12:5", Some(("file", "Example.as")));
    assert_semantic(&old, &key_set_changed, "position key-set change");

    // Metadata appears on one side only (entry added).
    let no_metadata = {
        let abc = single_class_abc("Example", 0, &[0x24, 0x07, 0x48], 0, 2, vec![], |_| {});
        abc_swf(0, "main", &abc)
    };
    for opts in [
        scripts(),
        DiffOptions {
            show_non_semantic: true,
            ..scripts()
        },
    ] {
        let report = diff_swfs(&old, &no_metadata, &opts).unwrap();
        assert_eq!(
            report.summary.modified, 1,
            "entry add must stay semantic: {report:#?}"
        );
        assert_eq!(
            report.summary.non_semantic_suppressed, 0,
            "entry add must not fold: {report:#?}"
        );
    }
}

#[test]
fn structure_position_metadata_drift_folds_into_non_semantic() {
    // c) Structure path: the position marker sits on a slot/const trait, so the drift shows
    //    up as a "{trait} metadata" FieldChange.
    let make = |position: &str| {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let cls_qname = pool::qname(&mut abc, package, "Holder");
        let const_ = {
            let mut t = const_trait(&mut abc, "Offset", 1, 0);
            let name_idx = pool::str_id(&mut abc, "__go_to_definition_help");
            let key_idx = pool::str_id(&mut abc, "pos");
            let value_idx = pool::str_id(&mut abc, position);
            abc.metadata.push(lumen::abc::Metadata {
                name: name_idx,
                keys: vec![key_idx],
                values: vec![value_idx],
            });
            t.attrs |= lumen::abc::trait_attr::METADATA;
            t.metadata.push(0);
            t
        };
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![
                Trait {
                    name: cls_qname,
                    attrs: 0,
                    data: TraitData::Class {
                        slot_id: 0,
                        class: 0,
                    },
                    metadata: vec![],
                },
                const_,
            ],
        });
        // The script init has no class to claim, so the const is a direct script trait; keep
        // the ABC valid by pushing an empty instance/class pair for the class trait.
        let iinit = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        abc.instances.push(Instance {
            name: cls_qname,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![],
        });
        abc_swf(0, "main", &abc)
    };
    let old = make("7:1");
    let new = make("9:4");

    let default = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(default.summary.modified, 0, "{default:#?}");
    assert_eq!(default.summary.non_semantic_suppressed, 1, "{default:#?}");
    assert!(
        default.scripts.is_empty(),
        "a purely non-semantic script must not appear: {default:#?}"
    );
    assert!(!default.has_differences(), "{default:#?}");

    let show = DiffOptions {
        show_non_semantic: true,
        ..scripts()
    };
    let forward = diff_swfs(&old, &new, &show).unwrap();
    assert!(forward.has_differences(), "{forward:#?}");
    let ScriptChange::Modified { structure, units } = &forward.scripts[0].change else {
        panic!("{forward:#?}");
    };
    assert!(units.is_empty(), "{forward:#?}");
    let metadata_field = structure
        .iter()
        .find(|f| f.field.contains("metadata"))
        .expect("metadata field");
    assert!(
        metadata_field.field.contains("(non-semantic)"),
        "{structure:?}"
    );
    assert!(
        metadata_field.old.contains("7:1") && metadata_field.new.contains("9:4"),
        "{metadata_field:?}"
    );

    let reverse = diff_swfs(&new, &old, &show).unwrap();
    let ScriptChange::Modified { structure, .. } = &reverse.scripts[0].change else {
        panic!("{reverse:#?}");
    };
    let metadata_field = structure
        .iter()
        .find(|f| f.field.contains("metadata"))
        .expect("metadata field");
    assert_eq!(
        metadata_field.old,
        forward_structure_new(&forward),
        "reverse old must be forward new"
    );
    assert!(
        metadata_field.new.contains("7:1"),
        "reverse new must be forward old: {metadata_field:?}"
    );

    let strict_report = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    assert_eq!(strict_report.summary.modified, 1, "{strict_report:#?}");
    let ScriptChange::Modified { structure, .. } = &strict_report.scripts[0].change else {
        panic!("{strict_report:#?}");
    };
    let metadata_field = structure
        .iter()
        .find(|f| f.field.contains("metadata"))
        .expect("metadata field");
    assert!(
        !metadata_field.field.contains("(non-semantic)"),
        "{structure:?}"
    );
    assert!(
        metadata_field.old.contains("7:1") && metadata_field.new.contains("9:4"),
        "{metadata_field:?}"
    );
}

fn forward_structure_new(report: &DiffReport) -> String {
    match &report.scripts[0].change {
        ScriptChange::Modified { structure, .. } => structure
            .iter()
            .find(|f| f.field.contains("metadata"))
            .map(|f| f.new.clone())
            .unwrap_or_default(),
        _ => panic!("{report:#?}"),
    }
}

#[test]
fn position_drift_alongside_a_body_change_stays_a_changed_method() {
    // d) When a real body change coexists with the drift, the body still reports Changed and
    //    only the position part folds away.
    let old = position_movie("12:5", None);
    let new_body = {
        let abc = single_class_abc("Example", 0, &[0x24, 0x08, 0x48], 0, 2, vec![], |abc| {
            attach_position_metadata(abc, "13:9", None);
        });
        abc_swf(0, "main", &abc)
    };
    let report = diff_swfs(&old, &new_body, &scripts()).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert_eq!(report.summary.non_semantic_suppressed, 0, "{report:#?}");
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("{report:#?}");
    };
    assert!(
        matches!(
            units[0].verdict,
            lumen::diff::SemanticVerdict::Changed {
                body: true,
                signature: false,
                metadata: false
            }
        ),
        "{units:#?}"
    );
    assert!(
        units[0].views.iter().any(|v| !v.hunks.is_empty()),
        "{units:#?}"
    );
    // S05: default semantic hunk must show the body change without leaking position-metadata drift.
    let default_hunks = hunk_text(&report);
    assert!(
        default_hunks.contains("return 7;") && default_hunks.contains("return 8;"),
        "{default_hunks}"
    );
    assert!(
        !default_hunks.contains("12:5")
            && !default_hunks.contains("13:9")
            && !default_hunks.contains("__go_to_definition_help"),
        "position metadata noise leaked into default hunk: {default_hunks}"
    );

    // Expanded (`show_non_semantic`) and strict `Pcode` views keep position metadata visible.
    for opts in [
        DiffOptions {
            show_non_semantic: true,
            ..scripts()
        },
        DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    ] {
        let verbose = diff_swfs(&old, &new_body, &opts).unwrap();
        let text = hunk_text(&verbose);
        assert!(
            text.contains("12:5") && text.contains("13:9"),
            "expanded/pcode view must keep position metadata visible: {text}"
        );
    }

    // Semantic summary: the drift-with-body case reads as a changed method, not metadata only.
    let mut stat = Vec::new();
    write_stat(&report, &mut stat, &RenderOptions::default()).unwrap();
    let stat = String::from_utf8(stat).unwrap();
    assert!(stat.contains("changed methods (1)"), "{stat}");
    assert!(!stat.contains("metadata only"), "{stat}");
}

/// Every emitted script/unit view must carry at least one hunk when `include_hunks` is enabled:
/// a unit whose digest says "changed" while the rendered text says "identical" would otherwise
/// render an empty header.
fn assert_no_empty_hunks(report: &DiffReport) {
    if !report.include_hunks {
        return;
    }
    for script in &report.scripts {
        match &script.change {
            ScriptChange::Modified { units, .. } | ScriptChange::Renamed { units, .. } => {
                for unit in units {
                    assert!(
                        !unit.views.is_empty(),
                        "unit {:?} emitted with no views: {report:#?}",
                        unit.name
                    );
                    for view in &unit.views {
                        assert!(
                            !view.hunks.is_empty(),
                            "unit {:?} emitted a {:?} view with no hunks: {report:#?}",
                            unit.name,
                            view.kind
                        );
                    }
                }
            }
            ScriptChange::Added { hunks } | ScriptChange::Removed { hunks } => {
                assert!(
                    !hunks.is_empty(),
                    "added/removed script {:?} emitted no hunks: {report:#?}",
                    script.key
                );
            }
        }
    }
}

/// Script text of every rendered hunk in the report, one line per hunk line, prefixed the
/// way the unified format prefixes it (`- `/`+ `/`  ` for context), so assertions can tell
/// the old side from the new one.
fn hunk_text(report: &DiffReport) -> String {
    let mut out = String::new();
    for script in &report.scripts {
        let units = match &script.change {
            ScriptChange::Modified { units, .. } | ScriptChange::Renamed { units, .. } => units,
            _ => continue,
        };
        for unit in units {
            for view in &unit.views {
                for hunk in &view.hunks {
                    for line in &hunk.lines {
                        let (sign, text) = match line {
                            DiffLine::Context(s) => ("  ", s),
                            DiffLine::Delete(s) => ("- ", s),
                            DiffLine::Insert(s) => ("+ ", s),
                        };
                        out.push_str(sign);
                        out.push_str(text);
                        out.push('\n');
                    }
                }
            }
        }
    }
    out
}

#[test]
fn activation_auto_slot_renumber_is_a_layout_difference() {
    // An automatic slot id is a positional fact of the declaration list: reordering the
    // traits and rewriting the `getslot` operand keeps the *named* member the same, but the
    // declared ids move, so the layout change itself must be reported (and rendered).
    let make = |first: &str, second: &str, slot: u8| {
        single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            abc.bodies[3].traits = vec![slot_trait(abc, first, 0), slot_trait(abc, second, 0)];
            // newactivation; pushscope; getscopeobject 0; getslot <slot>; returnvalue
            abc.bodies[3].code = vec![0x57, 0x30, 0x65, 0x00, 0x6c, slot, 0x48];
        })
    };
    let old = abc_swf(0, "main", &make("Alpha", "Beta", 1));
    let new = abc_swf(0, "main", &make("Beta", "Alpha", 2));

    // Default Auto renders the `.as` view; the layout change must still count.
    let auto = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(auto.is_complete(), "{auto:#?}");
    assert!(auto.has_differences(), "{auto:#?}");

    let pcode = DiffOptions {
        script_mode: ScriptMode::Pcode,
        context_lines: 12,
        ..scripts()
    };
    let report = diff_swfs(&old, &new, &pcode).unwrap();
    assert!(report.is_complete(), "{report:#?}");
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert_no_empty_hunks(&report);
    let text = hunk_text(&report);
    // Raw p-code reports the layout verbatim: the activation declarations reorder and the
    // `getslot` operand moves with them (1 -> 2); no name resolution is applied.
    assert!(
        text.lines()
            .any(|l| l.starts_with("- ") && l.contains("\"Alpha\"") && l.contains("declaration 0"))
            && text.lines().any(|l| l.starts_with("+ ")
                && l.contains("\"Beta\"")
                && l.contains("declaration 0")),
        "the activation declarations reorder: {text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("- ") && l.contains("getslot slot1"))
            && text
                .lines()
                .any(|l| l.starts_with("+ ") && l.contains("getslot slot2")),
        "the operand moves with the declaration order: {text}"
    );

    // The semantic mode still counts the layout change.
    let semantic_report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(semantic_report.summary.modified, 1, "{semantic_report:#?}");
    assert_no_empty_hunks(&semantic_report);

    // The `As` tier renders ActionScript only: no p-code view may appear in the report.
    let as_opts = DiffOptions {
        script_mode: ScriptMode::As,
        ..scripts()
    };
    let as_report = diff_swfs(&old, &new, &as_opts).unwrap();
    assert_eq!(as_report.summary.modified, 1, "{as_report:#?}");
    let ScriptChange::Modified { units, .. } = &as_report.scripts[0].change else {
        panic!("{as_report:#?}");
    };
    assert!(
        units[0]
            .views
            .iter()
            .all(|view| view.kind == CodeViewKind::As),
        "the As tier must not fall back to p-code: {units:#?}"
    );
    let strict_report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(strict_report.summary.modified, 1, "{strict_report:#?}");
    assert_no_empty_hunks(&strict_report);
}

#[test]
fn activation_fixed_slot_operand_after_reorder_names_a_different_member() {
    // The complementary case: the `getslot` operand stays 2 while the declaration order
    // moves which member sits at slot 2, so the instruction really addresses another
    // member. In the old order slot 2 is Beta; in the new order it is Alpha.
    let make = |first: &str, second: &str| {
        single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            abc.bodies[3].traits = vec![slot_trait(abc, first, 0), slot_trait(abc, second, 0)];
            abc.bodies[3].code = vec![0x57, 0x30, 0x65, 0x00, 0x6c, 0x02, 0x48];
        })
    };
    let old = abc_swf(0, "main", &make("Alpha", "Beta"));
    let new = abc_swf(0, "main", &make("Beta", "Alpha"));
    let opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        context_lines: 12,
        ..scripts()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert_no_empty_hunks(&report);
    let text = hunk_text(&report);
    // Raw p-code keeps the bare operand: `getslot 2` on both sides, while the activation
    // declaration order moved — which is exactly the changed addressing fact.
    assert!(
        text.lines().any(|l| l.contains("getslot slot2")),
        "the fixed operand id is verbatim: {text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("- ") && l.contains("\"Beta\"") && l.contains("declaration 1"))
            && text.lines().any(|l| l.starts_with("+ ")
                && l.contains("\"Alpha\"")
                && l.contains("declaration 1")),
        "the member at the addressed slot moved: {text}"
    );
}

/// The old/new text of the `structure` field matching `needle`, for declarations whose
/// layout moved but whose body text is identical on both sides.
fn structure_field(report: &DiffReport, needle: &str) -> Option<(String, String)> {
    for script in &report.scripts {
        if let ScriptChange::Modified { structure, .. } | ScriptChange::Renamed { structure, .. } =
            &script.change
        {
            for field in structure {
                if field.field.contains(needle) {
                    return Some((field.old.clone(), field.new.clone()));
                }
            }
        }
    }
    None
}

#[test]
fn explicit_activation_slot_is_reserved_before_automatic_ones() {
    // An explicit id is reserved first, so the automatic trait keeps id 1 in both
    // declaration orders and `getslot 1` names the same member: no difference at all.
    let make = |pinned_first: bool| {
        single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            let pinned = slot_trait(abc, "Pinned", 5);
            let auto = slot_trait(abc, "Auto", 0);
            abc.bodies[3].traits = if pinned_first {
                vec![pinned, auto]
            } else {
                vec![auto, pinned]
            };
            abc.bodies[3].code = vec![0x57, 0x30, 0x65, 0x00, 0x6c, 0x01, 0x48];
        })
    };
    let old = abc_swf(0, "main", &make(true));
    let new = abc_swf(0, "main", &make(false));
    for opts in [
        scripts(),
        DiffOptions {
            script_mode: ScriptMode::As,
            ..scripts()
        },
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert!(!report.has_differences(), "{report:#?}");
        assert_no_empty_hunks(&report);
    }
}

#[test]
fn class_static_auto_slot_renumber_is_a_layout_difference() {
    // Same rule on the class-static side: `getlocal0` binds to the class trait list, whose
    // automatic ids follow the static declaration order. The body is rewritten to keep
    // naming the same member, so the difference is the declaration layout only.
    let make = |first: &str, second: &str, slot: u8| {
        single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            let a = slot_trait(abc, first, 0);
            let b = slot_trait(abc, second, 0);
            abc.classes[0].traits.extend([a, b]);
            // getlocal0; getslot <slot>; returnvalue
            abc.bodies[1].code = vec![0xd0, 0x6c, slot, 0x48];
        })
    };
    let old = abc_swf(0, "main", &make("Alpha", "Beta", 1));
    let new = abc_swf(0, "main", &make("Beta", "Alpha", 2));
    for opts in [
        scripts(),
        DiffOptions {
            script_mode: ScriptMode::As,
            ..scripts()
        },
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert!(report.has_differences(), "{report:#?}");
        // The class-static trait declarations carry their moved automatic ids.
        let (old_decl, new_decl) =
            structure_field(&report, "Alpha").expect("Alpha declaration layout");
        assert!(
            old_decl.contains("declaration 0") || old_decl.contains("[slot 1]"),
            "old declaration: {old_decl}"
        );
        assert!(
            new_decl.contains("declaration 1") || new_decl.contains("[slot 2]"),
            "new declaration: {new_decl}"
        );
        // A layout-only change need not produce a unit hunk; whatever it does produce must
        // be real.
        assert_no_empty_hunks(&report);
    }
}

#[test]
fn script_auto_slots_resolve_through_the_global_scope_chain() {
    // `getglobalscope; pushscope; getscopeobject 0; getslot n` names the pushed global scope;
    // script-level automatic ids follow the same declaration-order rule as the other owners.
    let make = |first: &str, second: &str, slot: u8| {
        single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            let a = slot_trait(abc, first, 0);
            let b = slot_trait(abc, second, 0);
            abc.scripts[0].traits.extend([a, b]);
            // getglobalscope; pushscope; getscopeobject 0; getslot <slot>; returnvalue
            abc.bodies[0].code = vec![0x64, 0x30, 0x65, 0x00, 0x6c, slot, 0x48];
        })
    };
    // The class trait itself takes automatic id 1 first: class=1, Alpha=2, Beta=3 (old);
    // class=1, Beta=2, Alpha=3 (new), so Alpha moves 2 -> 3.
    let old = abc_swf(0, "main", &make("Alpha", "Beta", 2));
    let new = abc_swf(0, "main", &make("Beta", "Alpha", 3));
    for opts in [
        scripts(),
        DiffOptions {
            script_mode: ScriptMode::As,
            ..scripts()
        },
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert!(report.has_differences(), "{report:#?}");
        let (old_decl, new_decl) =
            structure_field(&report, "Alpha").expect("Alpha declaration layout");
        assert!(
            old_decl.contains("[slot 2]") || old_decl.contains("declaration 2"),
            "{old_decl}"
        );
        assert!(
            new_decl.contains("[slot 3]") || new_decl.contains("declaration 3"),
            "{new_decl}"
        );
        assert_no_empty_hunks(&report);
    }

    // Raw p-code reports the moved operand verbatim: the id shifted 2 -> 3 with the
    // declaration order, which is the layout fact this test pins.
    let pcode = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let report = diff_swfs(&old, &new, &pcode).unwrap();
    assert_no_empty_hunks(&report);
    let text = hunk_text(&report);
    assert!(
        !text.is_empty(),
        "raw p-code must emit non-empty hunks for the moved operand: {report:#?}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("- ") && l.contains("getslot slot2"))
            && text
                .lines()
                .any(|l| l.starts_with("+ ") && l.contains("getslot slot3")),
        "the raw operand move must be visible: {text}"
    );
}

#[test]
fn activation_function_binding_swap_is_reported() {
    // Two activation `function` traits swap which body they bind to. The method graph is
    // pinned by two `newfunction` instructions in fixed instruction order (their results
    // are discarded), so only the binding swap can explain the difference; it must show up
    // on the activation lines.
    let make = |left_first: bool| {
        single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            let left = named_method(abc, "left", &[0x24, 0x01, 0x48]);
            let right = named_method(abc, "right", &[0x24, 0x02, 0x48]);
            // Fixed graph order: newfunction left; pop; newfunction right; pop; returnvoid.
            abc.bodies[3].code = vec![0x40, left as u8, 0x29, 0x40, right as u8, 0x29, 0x47];
            let (ping, pong) = if left_first {
                (left, right)
            } else {
                (right, left)
            };
            abc.bodies[3].traits = vec![
                function_trait(abc, "ping", ping, 7),
                function_trait(abc, "pong", pong, 8),
            ];
        })
    };
    let old = abc_swf(0, "main", &make(true));
    let new = abc_swf(0, "main", &make(false));
    let opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert_no_empty_hunks(&report);
    let text = hunk_text(&report);
    // The closure targets are pinned by the fixed `newfunction` order in the body
    // (`left` is method#0, `right` is method#1), so the swap reads directly as ping/pong
    // exchanging targets.
    assert!(
        text.lines()
            .any(|l| l.starts_with("- ") && l.contains("\"ping\"") && l.contains("[target m4]")),
        "old ping must bind left (method#0): {text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("+ ") && l.contains("\"ping\"") && l.contains("[target m5]")),
        "new ping must bind right (method#1): {text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("- ") && l.contains("\"pong\"") && l.contains("[target m5]")),
        "old pong must bind right (method#1): {text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("+ ") && l.contains("\"pong\"") && l.contains("[target m4]")),
        "new pong must bind left (method#0): {text}"
    );
}

#[test]
fn same_signature_callstatic_switch_is_reported() {
    // Both callees carry the *same* method name and signature, so only their owning trait
    // QNames (`left` / `right`) distinguish them. Switching the callstatic operand must
    // therefore be resolved through the owner identity, never by signature alone.
    let make = |call_left: bool| {
        let mut abc = Abc::empty();
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let cls = pool::qname(&mut abc, pkg, "Example");
        let caller_name = pool::qname(&mut abc, pkg, "caller");
        let init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let left = named_method(&mut abc, "helper", &[0x24, 0x01, 0x48]);
        let right = named_method(&mut abc, "helper", &[0x24, 0x02, 0x48]);
        let target = if call_left { left } else { right };
        let caller = method(&mut abc, &[0xd0, 0x44, target as u8, 0x00, 0x48]);
        abc.methods[caller].name = pool::str_id(&mut abc, "caller");
        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        let left_name = pool::qname(&mut abc, pkg, "left");
        let right_name = pool::qname(&mut abc, pkg, "right");
        abc.classes.push(Class {
            cinit,
            traits: vec![
                Trait {
                    name: caller_name,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: caller,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: left_name,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: left,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: right_name,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: right,
                    },
                    metadata: vec![],
                },
            ],
        });
        abc.scripts.push(Script {
            init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class {
                    slot_id: 0,
                    class: 0,
                },
                metadata: vec![],
            }],
        });
        abc_swf(0, "main", &abc)
    };
    let old = make(true);
    let new = make(false);
    for opts in [
        DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
        scripts(),
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert_eq!(report.summary.modified, 1, "{report:#?}");
        assert_no_empty_hunks(&report);
        let text = hunk_text(&report);
        // The owner QNames are what tell the two same-signature callees apart.
        assert!(
            text.lines()
                .any(|l| l.starts_with("- ") && l.contains("callstatic") && l.contains("\"left\"")),
            "old callee must name its owning trait: {text}"
        );
        assert!(
            text.lines().any(|l| l.starts_with("+ ")
                && l.contains("callstatic")
                && l.contains("\"right\"")),
            "new callee must name its owning trait: {text}"
        );
    }
}

#[test]
fn constant_pool_reordering_is_clean_and_changed_views_never_emit_empty_hunks() {
    // Pool order is not program identity: only the resolved value is compared. A reorder
    // alone must be silent in every mode, and a genuine value change must render hunks.
    let make = |first: &str, second: &str, value: &str| {
        single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            let a = pool::str_id(abc, first);
            let b = pool::str_id(abc, second);
            let target = if value == first { a } else { b };
            // pushstring <target>; pop; returnvalue
            abc.bodies[3].code = vec![0x2c, target as u8, 0x29, 0x48];
        })
    };
    let old = abc_swf(0, "main", &make("alpha", "beta", "beta"));
    let reordered = abc_swf(0, "main", &make("beta", "alpha", "beta"));
    for opts in [
        scripts(),
        DiffOptions {
            script_mode: ScriptMode::As,
            ..scripts()
        },
        DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
        DiffOptions {
            show_non_semantic: true,
            ..scripts()
        },
    ] {
        let report = diff_swfs(&old, &reordered, &opts).unwrap();
        assert!(report.is_complete(), "{report:#?}");
        assert!(!report.has_differences(), "{report:#?}");
        assert_no_empty_hunks(&report);
    }

    // `gamma` replaces `beta` while both strings keep their reordered positions.
    let changed = abc_swf(0, "main", &make("beta", "gamma", "gamma"));
    for (opts, expected_view) in [
        (scripts(), CodeViewKind::As),
        (
            DiffOptions {
                script_mode: ScriptMode::As,
                ..scripts()
            },
            CodeViewKind::As,
        ),
        (
            DiffOptions {
                script_mode: ScriptMode::Pcode,
                ..scripts()
            },
            CodeViewKind::RawPcode,
        ),
        (
            DiffOptions {
                show_non_semantic: true,
                ..scripts()
            },
            CodeViewKind::As,
        ),
    ] {
        let report = diff_swfs(&old, &changed, &opts).unwrap();
        assert!(report.has_differences(), "{report:#?}");
        let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
            panic!("{report:#?}");
        };
        assert_eq!(units[0].views[0].kind, expected_view, "{units:#?}");
        assert_no_empty_hunks(&report);
    }
}

#[test]
fn jump_into_instruction_middle_keeps_the_method_graph_visible() {
    // `iftrue` into the middle of `pushbyte` forces the recovery disassembler. Identical
    // damaged bodies must stay stable (no duplicate/overlapping graph entries), and a
    // boundary vs mid-instruction target must render as a real difference.
    let make = |target: i32| {
        let mut code = vec![0x11];
        code.push((target & 0xff) as u8);
        code.extend([((target >> 8) & 0xff) as u8, ((target >> 16) & 0xff) as u8]);
        // 4: pushbyte 1 (two bytes); 6: returnvoid. Target 5 is inside the pushbyte.
        code.extend([0x24, 0x01, 0x47]);
        single_class_abc("Example", 0, &code, 0, 2, vec![], |_| {})
    };
    let mid = abc_swf_with_defects(
        0,
        "main",
        &make(1),
        "mid-instruction branch target fixture",
        &[Defect::BranchTarget],
    );
    let boundary = abc_swf(0, "main", &make(0));

    // The damaged body diffs against itself without panicking or reporting a phantom change.
    let same = diff_swfs(&mid, &mid, &scripts()).unwrap();
    assert!(same.is_complete(), "{same:#?}");
    assert!(!same.has_differences(), "{same:#?}");

    let opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let report = diff_swfs(&boundary, &mid, &opts).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(
        text.contains("invalid-ofs0005") || text.contains("undecoded bytecode"),
        "mid-instruction target must stay visible: {text}"
    );
    assert_no_empty_hunks(&report);
}

#[test]
fn out_of_bounds_string_operands_compare_by_index_and_value() {
    // `pushstring <idx>` past the end of the string pool must keep its index visible: two
    // identical dangling indices are the same program, distinct ones are different, and a
    // valid operand vs an out-of-bounds one differs by value, not by "both unreadable".
    //
    // The operand is a u30, so the dangling ids stay below 0x80 to remain single-byte
    // encodings; the fixture registers only a handful of strings, well under 40.
    let make = |operand: Option<&str>, dangling: u8| {
        single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            let op = match operand {
                Some(text) => pool::str_id(abc, text) as u8,
                None => dangling,
            };
            // pushstring <op>; returnvalue
            abc.bodies[3].code = vec![0x2c, op, 0x48];
        })
    };
    let valid = abc_swf(0, "main", &make(Some("present"), 0));
    let oob_40 = abc_swf_with_defects(
        0,
        "main",
        &make(None, 40),
        "out-of-bounds string operand 40",
        &[Defect::BytecodeOperandIndex],
    );
    let oob_41 = abc_swf_with_defects(
        0,
        "main",
        &make(None, 41),
        "out-of-bounds string operand 41",
        &[Defect::BytecodeOperandIndex],
    );

    // Sanity: inspect the real fixture's parsed string pool, not an unrelated empty ABC.
    let parsed = first_abc_of(&valid);
    let registered = parsed
        .constants
        .strings
        .iter()
        .skip(1)
        .position(|s| s == "present")
        .expect("fixture registers `present` in its string pool")
        + 1;
    assert!(
        registered > 0 && registered < 40,
        "fixture pool index {registered} (pool len {})",
        parsed.constants.strings.len()
    );
    assert_eq!(
        parsed.constants.string(registered),
        Some("present"),
        "fixture string must resolve at its recorded index"
    );
    assert!(
        parsed.constants.string(40).is_none() && parsed.constants.string(41).is_none(),
        "dangling ids 40/41 must lie past the fixture string pool (len {})",
        parsed.constants.strings.len()
    );
    assert_eq!(
        parsed.body(3).expect("run body").code,
        vec![0x2c, registered as u8, 0x48],
        "fixture body must reference the parsed pool index"
    );

    let opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let report = diff_swfs(&valid, &oob_40, &opts).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert_no_empty_hunks(&report);
    let text = hunk_text(&report);
    assert!(text.contains("\"present\""), "{text}");
    assert!(text.contains("UnknownString(40)"), "{text}");

    // Two identical out-of-bounds operands are the same program, not a difference.
    let same = diff_swfs(&oob_40, &oob_40, &opts).unwrap();
    assert!(!same.has_differences(), "{same:#?}");

    // And a different dangling index is a different program.
    let moved = diff_swfs(&oob_40, &oob_41, &opts).unwrap();
    assert_eq!(moved.summary.modified, 1, "{moved:#?}");
    assert_no_empty_hunks(&moved);
    let moved_text = hunk_text(&moved);
    assert!(
        moved_text.contains("UnknownString(40)") && moved_text.contains("UnknownString(41)"),
        "{moved_text}"
    );
}

#[test]
fn activation_state_is_scoped_to_its_own_abc_tag() {
    // A tag's activation object and scope chain must not leak into a sibling DoABC2 tag:
    // changing only tag A leaves tag B's unresolved `getslot 1` untouched.
    let make = |a_traits: bool| {
        let tag_a = abc_tag(
            0,
            "a",
            &single_class_abc("ExampleA", 0, &[0x47], 0, 2, vec![], |abc| {
                if a_traits {
                    abc.bodies[3].traits = vec![slot_trait(abc, "Alpha", 0)];
                    abc.bodies[3].code = vec![0x57, 0x30, 0x65, 0x00, 0x6c, 0x01, 0x48];
                }
            }),
        );
        let tag_b = abc_tag(
            0,
            "b",
            &single_class_abc("ExampleB", 0, &[], 0, 2, vec![], |abc| {
                // getglobalscope; getslot 1; returnvalue: no script slot maps to 1.
                abc.bodies[3].code = vec![0x64, 0x6c, 0x01, 0x48];
            }),
        );
        swf(vec![tag_a, tag_b])
    };
    let old = make(true);
    let new = make(false);
    let opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(report.is_complete(), "{report:#?}");
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    let keys: Vec<&str> = report.scripts.iter().map(|s| s.key.as_str()).collect();
    assert!(keys.iter().any(|k| k.contains("ExampleA")), "{keys:?}");
    assert!(
        !keys.iter().any(|k| k.contains("ExampleB")),
        "sibling tag must stay clean: {keys:?}"
    );
    assert_no_empty_hunks(&report);

    // The pairwise diff is symmetric and still sees exactly one changed tag.
    let reverse = diff_swfs(&new, &old, &opts).unwrap();
    assert_eq!(reverse.summary.modified, 1, "{reverse:#?}");
}

#[test]
fn deep_nested_define_sprite_reports_incomplete() {
    let make_nested_sprite_swf = |depth: u16| {
        let mut inner = Tag::new(code::SHOW_FRAME, vec![]);
        for id in (1..=depth).rev() {
            let mut body = id.to_le_bytes().to_vec();
            body.extend(1u16.to_le_bytes());
            let mut w = lumen::io::Writer::new();
            inner.write(&mut w);
            Tag::new(code::SHOW_FRAME, vec![]).write(&mut w);
            Tag::new(code::END, vec![]).write(&mut w);
            body.extend(w.data);
            inner = Tag::new(code::DEFINE_SPRITE, body);
        }
        swf(vec![inner])
    };
    let old = make_nested_sprite_swf(18);
    let new = make_nested_sprite_swf(18);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(!report.is_complete(), "{report:#?}");
    assert!(
        report
            .incomplete
            .iter()
            .any(|i| i.reason.contains("DefineSprite")),
        "{report:#?}"
    );
}

// -- Non-semantic folding: implicit receiver and instance slot renumbering -----------------------

/// A class whose `readState` method reads the instance field `state` either through the
/// implicit receiver (`getlex`) or through `getlocal0; getproperty` (the shape a rebuild
/// produces). Both name the same instance slot trait.
#[test]
fn implicit_receiver_argument_call_folds() {
    // A call with an argument differs between `go("a")` (`findpropstrict` receiver) and
    // `this.go("a")` (`getlocal0`) only in the receiver producer; the AST is identical and
    // the folded p-code must match. The opposite side keeps the call's argument count.
    let make = |explicit: bool| {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let cls = pool::qname(&mut abc, package, "Demo");
        let go = pool::qname(&mut abc, package, "go");
        let text = pool::str_id(&mut abc, "a");
        let body = if explicit {
            vec![0xd0, 0x30, 0xd0, 0x24, text as u8, 0x2c, text as u8]
        } else {
            vec![0xd0, 0x30, 0x5d, go as u8, 0x24, text as u8, 0x2c, text as u8]
        };
        // Use real callproperty+returnvalue instructions instead of the placeholder bytes.
        let mut code = vec![0xd0, 0x30];
        if explicit {
            code.push(0xd0);
        } else {
            code.extend([0x5d, go as u8]);
        }
        code.extend([0x2c, text as u8, 0x46, go as u8, 0x01, 0x48]);
        let _ = body;
        let go_m = method(&mut abc, &code);
        let go_name = pool::qname(&mut abc, package, "go");
        abc.methods[go_m].name = pool::str_id(&mut abc, "go");
        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![Trait {
                name: go_name,
                attrs: 0,
                data: TraitData::Method { disp_id: 0, method: go_m },
                metadata: vec![],
            }],
        });
        abc.classes.push(Class { cinit, traits: vec![] });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class { slot_id: 0, class: 0 },
                metadata: vec![],
            }],
        });
        abc_swf(0, "main", &abc)
    };
    let disposed = make(false);
    let explicit = make(true);
    for (a, b) in [(&disposed, &explicit), (&explicit, &disposed)] {
        let report = diff_swfs(a, b, &scripts()).unwrap();
        assert!(!report.has_differences(), "receiver-only call argument must fold: {report:#?}");
        assert!(report.summary.non_semantic_suppressed >= 1, "{report:#?}");
    }
    let pcode = diff_swfs(
        &disposed,
        &explicit,
        &DiffOptions { script_mode: ScriptMode::Pcode, ..scripts() },
    )
    .unwrap();
    assert!(pcode.has_differences(), "{pcode:#?}");
}

fn receiver_abc(implicit: bool) -> Swf {
    let mut abc = Abc::empty();
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let cls_qname = pool::qname(&mut abc, package, "Demo");
    let field_name = pool::qname(&mut abc, package, "state");
    // getlex <state>; returnvalue  vs  getlocal0; getproperty <state>; returnvalue
    let body = if implicit {
        vec![0x60, field_name as u8, 0x48]
    } else {
        vec![0xd0, 0x66, field_name as u8, 0x48]
    };
    let read = method(&mut abc, &body);
    let read_name = pool::qname(&mut abc, package, "readState");
    abc.instances.push(Instance {
        name: cls_qname,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![
            Trait {
                name: field_name,
                attrs: 0,
                data: TraitData::Slot {
                    slot_id: 0,
                    type_name: 0,
                    value: None,
                },
                metadata: vec![],
            },
            Trait {
                name: read_name,
                attrs: 0,
                data: TraitData::Method {
                    disp_id: 0,
                    method: read,
                },
                metadata: vec![],
            },
        ],
    });
    abc.classes.push(Class {
        cinit,
        traits: vec![],
    });
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name: cls_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    abc_swf(0, "main", &abc)
}

fn changed_body(report: &DiffReport) -> bool {
    report.scripts.iter().any(|script| match &script.change {
        ScriptChange::Modified { units, .. } | ScriptChange::Renamed { units, .. } => units
            .iter()
            .any(|unit| matches!(unit.verdict, SemanticVerdict::Changed { body: true, .. })),
        _ => false,
    })
}

#[test]
fn implicit_receiver_is_non_semantic_and_symmetric() {
    let implicit = receiver_abc(true);
    let explicit = receiver_abc(false);
    // Default mode and `show_non_semantic` prune the AST-equivalent receiver; --semantic-strict
    // and raw p-code keep the body difference verbatim by design.
    let report = diff_swfs(&implicit, &explicit, &scripts()).unwrap();
    assert!(!report.has_differences(), "{report:#?}");
    assert!(report.summary.non_semantic_suppressed >= 1, "{report:#?}");
    let reverse = diff_swfs(&explicit, &implicit, &scripts()).unwrap();
    assert!(!reverse.has_differences(), "{reverse:#?}");
    assert!(reverse.summary.non_semantic_suppressed >= 1, "{reverse:#?}");

    // `show_non_semantic` keeps the unit, annotated.
    let shown = diff_swfs(
        &implicit,
        &explicit,
        &DiffOptions {
            show_non_semantic: true,
            ..scripts()
        },
    )
    .unwrap();
    assert!(shown.has_differences(), "{shown:#?}");
    let casual = shown.scripts.iter().any(|script| match &script.change {
        ScriptChange::Modified { units, .. } => units
            .iter()
            .any(|unit| unit.verdict == SemanticVerdict::NonSemantic),
        _ => false,
    });
    assert!(casual, "{shown:#?}");

    // Raw p-code keeps the body difference verbatim.
    let opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    {
        let reported = diff_swfs(&implicit, &explicit, &opts).unwrap();
        assert!(reported.has_differences(), "{reported:#?}");
        assert!(changed_body(&reported), "{reported:#?}");
        let reverse = diff_swfs(&explicit, &implicit, &opts).unwrap();
        assert!(changed_body(&reverse), "{reverse:#?}");
    }
}

#[test]
fn instance_auto_slot_renumber_is_folded_layout_noise() {
    // Same two instance fields declared in the other order: the automatic ids swap, the
    // member definitions do not. Bodies never reference the ids here.
    let make = |first: &str, second: &str| {
        single_class_abc("Example", 0, &[0x47], 0, 2, vec![], |abc| {
            let a = slot_trait(abc, first, 0);
            let b = slot_trait(abc, second, 0);
            abc.classes[0].traits.clear();
            abc.instances[0].traits.extend([a, b]);
        })
    };
    let old = abc_swf(0, "main", &make("Alpha", "Beta"));
    let new = abc_swf(0, "main", &make("Beta", "Alpha"));

    for opts in [
        scripts(),
        DiffOptions {
            script_mode: ScriptMode::As,
            ..scripts()
        },
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert!(!report.has_differences(), "{report:#?}");
        assert!(report.summary.non_semantic_suppressed >= 1, "{report:#?}");
        let reverse = diff_swfs(&new, &old, &opts).unwrap();
        assert!(!reverse.has_differences(), "{reverse:#?}");
        assert!(reverse.summary.non_semantic_suppressed >= 1, "{reverse:#?}");
    }

    // `show_non_semantic` keeps both fields, labelled.
    let shown = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            show_non_semantic: true,
            ..scripts()
        },
    )
    .unwrap();
    assert!(shown.has_differences(), "{shown:#?}");
    let labelled: Vec<_> = shown
        .scripts
        .iter()
        .flat_map(|script| match &script.change {
            ScriptChange::Modified { structure, .. } => structure
                .iter()
                .filter(|field| field.field.contains("(non-semantic)"))
                .map(|field| field.field.clone())
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(labelled.len(), 2, "{shown:#?}");
    assert!(
        labelled.iter().any(|field| field.contains("Alpha")),
        "{labelled:?}"
    );

    // Raw p-code reports the ids verbatim and never adds the non-semantic suffix.
    let strict = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    assert!(strict.has_differences(), "{strict:#?}");
    let fields: Vec<_> = strict
        .scripts
        .iter()
        .flat_map(|script| match &script.change {
            ScriptChange::Modified { structure, .. } => structure
                .iter()
                .map(|field| field.field.clone())
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    assert!(
        fields.iter().any(|field| field == "trait Alpha (slot)"),
        "{fields:?}"
    );
    assert!(
        fields.iter().all(|field| !field.contains("(non-semantic)")),
        "{fields:?}"
    );
}

/// A class with an instance `effectnm` field and one `tick` method that decrements it. The
/// old spelling is a `findproperty`/`getlex`/`decrement`/`initproperty` sequence (prints as
/// `effectnm = effectnm - 1;`), the new one uses `this` (`getlocal0`/`getproperty`).
fn counter_abc(use_this: bool) -> Swf {
    let mut abc = Abc::empty();
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let cls_qname = pool::qname(&mut abc, package, "Demo");
    let field_name = pool::qname(&mut abc, package, "effectnm");
    let body = if use_this {
        // getlocal0; getlocal0; getproperty effectnm; decrement; initproperty effectnm
        vec![
            0xd0,
            0xd0,
            0x66,
            field_name as u8,
            0x93,
            0x68,
            field_name as u8,
            0x47,
        ]
    } else {
        // findproperty effectnm; getlex effectnm; decrement; initproperty effectnm
        vec![
            0x5e,
            field_name as u8,
            0x60,
            field_name as u8,
            0x93,
            0x68,
            field_name as u8,
            0x47,
        ]
    };
    let tick = method(&mut abc, &body);
    let tick_name = pool::qname(&mut abc, package, "tick");
    abc.instances.push(Instance {
        name: cls_qname,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![
            Trait {
                name: field_name,
                attrs: 0,
                data: TraitData::Slot {
                    slot_id: 0,
                    type_name: 0,
                    value: None,
                },
                metadata: vec![],
            },
            Trait {
                name: tick_name,
                attrs: 0,
                data: TraitData::Method {
                    disp_id: 0,
                    method: tick,
                },
                metadata: vec![],
            },
        ],
    });
    abc.classes.push(Class {
        cinit,
        traits: vec![],
    });
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name: cls_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    abc_swf(0, "main", &abc)
}

/// A class with one instance slot whose initializer is written as an exact integral
/// `double(...)` or the equivalent `Integer(...)`. A second instance field declared on the
/// other side of the pair also moves the automatic slot ids, exercising the combined
/// numeric-respelling + instance-renumber fold.
fn numeric_default_abc(as_double: bool) -> Swf {
    let mut abc = Abc::empty();
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let cls_qname = pool::qname(&mut abc, package, "Demo");
    let field_name = pool::qname(&mut abc, package, "ballId");
    let filler_name = pool::qname(&mut abc, package, "filler");
    let (kind, index) = if as_double {
        (0x06, pool::double_id(&mut abc, 17039362.0))
    } else {
        (0x03, pool::int_id(&mut abc, 17039362))
    };
    let ball_id = Trait {
        name: field_name,
        attrs: 0,
        data: TraitData::Slot {
            slot_id: 0,
            type_name: 0,
            value: Some(ValueKind { kind, index }),
        },
        metadata: vec![],
    };
    let filler = Trait {
        name: filler_name,
        attrs: 0,
        data: TraitData::Slot {
            slot_id: 0,
            type_name: 0,
            value: None,
        },
        metadata: vec![],
    };
    let traits = if as_double {
        vec![filler, ball_id]
    } else {
        vec![ball_id, filler]
    };
    abc.instances.push(Instance {
        name: cls_qname,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits,
    });
    abc.classes.push(Class {
        cinit,
        traits: vec![],
    });
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name: cls_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    abc_swf(0, "main", &abc)
}

fn structure_field_names(report: &DiffReport) -> Vec<String> {
    report
        .scripts
        .iter()
        .flat_map(|script| match &script.change {
            ScriptChange::Modified { structure, .. } | ScriptChange::Renamed { structure, .. } => {
                structure
                    .iter()
                    .map(|field| field.field.clone())
                    .collect::<Vec<_>>()
            }
            _ => Vec::new(),
        })
        .collect()
}

#[test]
fn standalone_update_statement_is_folded_as_non_semantic() {
    let old = counter_abc(false);
    let new = counter_abc(true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(!report.has_differences(), "{report:#?}");
    assert!(report.summary.non_semantic_suppressed >= 1, "{report:#?}");
    let reverse = diff_swfs(&new, &old, &scripts()).unwrap();
    assert!(!reverse.has_differences(), "{reverse:#?}");
    assert!(reverse.summary.non_semantic_suppressed >= 1, "{reverse:#?}");

    // `show_non_semantic` keeps the unit, annotated.
    let shown = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            show_non_semantic: true,
            ..scripts()
        },
    )
    .unwrap();
    assert!(shown.has_differences(), "{shown:#?}");
    let non_semantic = shown.scripts.iter().any(|script| match &script.change {
        ScriptChange::Modified { units, .. } => units
            .iter()
            .any(|unit| unit.verdict == SemanticVerdict::NonSemantic),
        _ => false,
    });
    assert!(non_semantic, "{shown:#?}");

    // The verbatim mode keeps the spelling difference.
    let opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    {
        let reported = diff_swfs(&old, &new, &opts).unwrap();
        assert!(reported.has_differences(), "{reported:#?}");
        let ScriptChange::Modified { units, .. } = &reported.scripts[0].change else {
            panic!("expected Modified demo.Demo: {reported:#?}");
        };
        assert_eq!(units[0].name, "tick", "{reported:#?}");
        assert!(units[0]
            .views
            .iter()
            .any(|view| !view.hunks.is_empty()), "{units:#?}");
        let raw_text = hunk_text(&reported);
        assert!(
            raw_text.contains("findproperty") && raw_text.contains("getproperty"),
            "raw p-code must show the lookup opcode swap: {raw_text}"
        );
    }
}

#[test]
fn exact_numeric_default_is_folded_as_non_semantic() {
    let as_double = numeric_default_abc(true);
    let as_int = numeric_default_abc(false);
    let report = diff_swfs(&as_double, &as_int, &scripts()).unwrap();
    assert!(!report.has_differences(), "{report:#?}");
    assert!(report.summary.non_semantic_suppressed >= 1, "{report:#?}");
    let reverse = diff_swfs(&as_int, &as_double, &scripts()).unwrap();
    assert!(!reverse.has_differences(), "{reverse:#?}");
    assert!(reverse.summary.non_semantic_suppressed >= 1, "{reverse:#?}");

    let shown = diff_swfs(
        &as_double,
        &as_int,
        &DiffOptions {
            show_non_semantic: true,
            ..scripts()
        },
    )
    .unwrap();
    assert!(shown.has_differences(), "{shown:#?}");
    assert!(
        structure_field_names(&shown)
            .iter()
            .any(|field| field.contains("ballId") && field.contains("(non-semantic)")),
        "{shown:#?}"
    );

    let strict = diff_swfs(
        &as_double,
        &as_int,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    assert!(strict.has_differences(), "{strict:#?}");
    let fields = structure_field_names(&strict);
    assert!(
        fields.iter().any(|field| field.contains("ballId")),
        "{fields:?}"
    );
    assert!(
        fields.iter().all(|field| !field.contains("(non-semantic)")),
        "{fields:?}"
    );
}

#[test]
fn verdict_only_reports_keep_counts_and_drop_hunks() {
    let old = abc_swf(
        0,
        "main",
        &single_class_abc(
            "Example",
            2,
            &[0xd1, 0xd2, 0xa0, 0x48],
            0,
            2,
            vec![],
            |_| {},
        ),
    );
    let new = abc_swf(
        0,
        "main",
        &single_class_abc(
            "Example",
            2,
            &[0xd1, 0xd2, 0xc5, 0x48],
            0,
            2,
            vec![],
            |_| {},
        ),
    );

    // Exercise verdict-only vs full hunks in p-code mode on a real bytecode difference.
    let with_hunks = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let full = diff_swfs(&old, &new, &with_hunks).unwrap();
    assert!(full.has_differences(), "{full:#?}");
    assert!(full.include_hunks);
    let ScriptChange::Modified { units, .. } = &full.scripts[0].change else {
        panic!("{full:#?}");
    };
    assert!(
        !units[0].views.is_empty() && !units[0].views[0].hunks.is_empty(),
        "{units:#?}"
    );

    // Hunks off: the same verdict, counts, and summary with no rendered text at all.
    let verdict_only = DiffOptions {
        include_hunks: false,
        ..with_hunks.clone()
    };
    let lean = diff_swfs(&old, &new, &verdict_only).unwrap();
    assert!(!lean.include_hunks);
    assert!(lean.has_differences(), "{lean:#?}");
    assert_eq!(lean.summary.modified, full.summary.modified, "{lean:#?}");
    assert_eq!(
        lean.semantic_summary(0),
        full.semantic_summary(0),
        "the summary must not depend on hunks"
    );
    let ScriptChange::Modified { units, .. } = &lean.scripts[0].change else {
        panic!("{lean:#?}");
    };
    assert!(units.iter().all(|unit| unit.views.is_empty()), "{units:#?}");

    // A self-diff stays empty in the verdict-only mode.
    let same = diff_swfs(&old, &old, &verdict_only).unwrap();
    assert!(!same.has_differences(), "{same:#?}");
}

// -- Generated register renumbering: `localN` cascade after a temp insertion ---------------------

/// A class whose `run` method binds a contiguous run of generated registers and then reads one
/// of them. `shift` inserts a temp before every binding, which renumbers all of them by one;
/// `read` selects the register the final `return` reads. Registers start at 1 so the old body
/// has no slot-0 local.
fn generated_registers_abc(shift: bool, read: u8) -> Swf {
    const LOCALS: u8 = 24;
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    for n in 0..3 {
        abc.methods.push(MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        abc.body_of.push(Some(abc.bodies.len()));
        abc.bodies.push(MethodBody {
            method: n,
            max_stack: 8,
            max_regs: 64,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code: vec![0x47],
            exceptions: vec![],
            traits: vec![],
        });
    }
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let cls_qname = pool::qname(&mut abc, package, "Example");
    let run_qname = pool::qname(&mut abc, package, "run");
    abc.instances.push(Instance {
        name: cls_qname,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit: 1,
        traits: vec![],
    });
    abc.classes.push(Class {
        cinit: 2,
        traits: vec![Trait {
            name: run_qname,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: 0,
            },
            metadata: vec![],
        }],
    });
    abc.scripts.push(Script {
        init: 2,
        traits: vec![Trait {
            name: cls_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    let mut pcode = String::from("getlocal0\npushscope\n");
    let base = if shift {
        pcode.push_str("pushbyte 99\nsetlocal 1\n");
        2u8
    } else {
        1
    };
    for value in 0..LOCALS {
        pcode.push_str(&format!("pushbyte {value}\nsetlocal {}\n", base + value));
    }
    pcode.push_str(&format!("getlocal {read}\nreturnvalue"));
    let text = lumen::abc::pcode::method_pcode(&abc, 0);
    let head = text.find("      code\n").unwrap() + "      code\n".len();
    let tail = text.find("      end ; code").unwrap();
    let text = format!("{}{}\n{}", &text[..head], pcode, &text[tail..]);
    lumen::abc::asm::assemble_method(&mut abc, 0, None, &text).unwrap();
    abc_swf(0, "main", &abc)
}

/// The rendered `.as` hunk changes of the only modified unit, one entry per hunk line, with the
/// side sign as a prefix. Panics when the report holds anything but one modified script.
fn script_hunk_lines(report: &DiffReport) -> Vec<String> {
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("expected one modified script: {report:#?}");
    };
    units
        .iter()
        .flat_map(|unit| unit.views.iter())
        .flat_map(|view| view.hunks.iter())
        .flat_map(|hunk| hunk.lines.iter())
        .map(|line| match line {
            DiffLine::Context(text) => format!("  {text}"),
            DiffLine::Delete(text) => format!("- {text}"),
            DiffLine::Insert(text) => format!("+ {text}"),
        })
        .collect()
}

#[test]
fn inserted_temp_renumbering_does_not_split_the_whole_body() {
    // The new version inserts one temp at the top, so every later `localN` becomes `local(N+1)`.
    // Without register-aware alignment that is a `- / +` pair on every line; with it, the body
    // stays context and only the temp insertion remains visible.
    let old = generated_registers_abc(false, 1);
    let new = generated_registers_abc(true, 2);
    // Wide context so the assertions can see the untouched tail of the body.
    let opts = DiffOptions {
        context_lines: 32,
        ..scripts()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    let shown = script_hunk_lines(&report);
    let changed: Vec<&String> = shown
        .iter()
        .filter(|line| !line.starts_with("  "))
        .collect();
    assert!(
        changed.len() <= 3,
        "a whole-function renumbering must not become per-line edits: {shown:#?}"
    );
    // The inserted temp and the one line it displaced are what changed.
    assert!(
        shown.iter().any(|line| line == "+ var local0:int = 99;"),
        "the new temp must be visible: {shown:#?}"
    );
    assert!(
        shown
            .iter()
            .any(|line| line.starts_with("+ ") && line.contains("var local1:int = 0;")),
        "the first renumbered binding must be visible: {shown:#?}"
    );
    // The unchanged skeleton is context, rendered from the new side.
    assert!(
        shown.iter().any(|line| line == "  var local23:int = 22;"),
        "the tail of the body must stay context: {shown:#?}"
    );
    assert!(
        shown.iter().any(|line| line == "  return local1;"),
        "the unchanged return must stay context: {shown:#?}"
    );
    // No limit note: the alignment finished well inside the distance cap.
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("{report:#?}");
    };
    for unit in units {
        for view in &unit.views {
            for hunk in &view.hunks {
                assert!(
                    hunk.header_note.is_none(),
                    "no distance-limit note expected: {hunk:?}"
                );
            }
        }
    }
}

#[test]
fn single_register_reassignment_is_never_folded_into_context() {
    // Same body, no insertion; the final `return` reads `local1` instead of `local0`. That is a
    // real program change and must render as exactly one `- / +` pair.
    let old = generated_registers_abc(false, 1);
    let new = generated_registers_abc(false, 2);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    let shown = script_hunk_lines(&report);
    assert!(
        shown.iter().any(|line| line == "- return local0;"),
        "{shown:#?}"
    );
    assert!(
        shown.iter().any(|line| line == "+ return local1;"),
        "{shown:#?}"
    );
    assert_eq!(
        shown.iter().filter(|line| !line.starts_with("  ")).count(),
        2,
        "the single real substitution must be the only edit: {shown:#?}"
    );
}

// -- Three-tier mode coverage: auto fallback / as no-fallback / pcode verbatim ---------------

/// A body whose `iftrue` at offset 0 (4 bytes, operand relative to its end) jumps to the
/// absolute target `target`:
///   0: iftrue <target> (4 bytes)
///   4: pushbyte 1      (2 bytes: offsets 4..6; interior byte 5)
///   6: pushbyte 2      (2 bytes: offsets 6..8; interior byte 7)
///   8: returnvoid      (1 byte)
/// Instruction boundaries are 4, 6, 8 (and code end 9); 5 and 7 are instruction interiors.
/// A target inside an instruction makes disassembly fail as damaged bytecode.
fn mid_instruction_jump_abc(target: i32) -> Swf {
    abc_swf(0, "main", &mid_instruction_jump_fixture(target))
}

/// The same fixture builder with an intentionally illegal branch target; tests that expect
/// the damaged-bytecode path use this explicit entry rather than silently bypassing validation.
fn mid_instruction_jump_abc_deliberately_invalid(target: i32) -> Swf {
    abc_swf_with_defects(
        0,
        "main",
        &mid_instruction_jump_fixture(target),
        "mid-instruction branch target fixture",
        &[Defect::BranchTarget],
    )
}

fn mid_instruction_jump_fixture(target: i32) -> Abc {
    let imm = target.checked_sub(4).expect("branch target relative to instruction end");
    let mut code = vec![0x11];
    code.push((imm & 0xff) as u8);
    code.push(((imm >> 8) & 0xff) as u8);
    code.push(((imm >> 16) & 0xff) as u8);
    code.extend([0x24, 0x01, 0x24, 0x02, 0x47]);
    single_class_abc("Example", 0, &code, 0, 2, vec![], |_| {})
}

/// Parses the first DoABC2 payload out of a fixture movie.
fn first_abc_of(movie: &Swf) -> Abc {
    let tag = movie
        .timeline
        .tags
        .iter()
        .find(|tag| tag.code == code::DO_ABC2)
        .expect("fixture carries a DoABC2 tag");
    let (abc_bytes, _) = lumen::abc::tag_abc(tag).expect("DoABC2 payload");
    Abc::parse(abc_bytes).expect("fixture ABC parses")
}

/// The `run` method of the single class fixture: whether a branch or switch target lands
/// inside an instruction instead of on a decoded instruction boundary.
fn run_disasm_fails(movie: &Swf) -> bool {
    let abc = first_abc_of(movie);
    let body = abc.body(3).expect("class run method has a body");
    let dialect = lumen::abc::opcodes::Dialect::of(abc.major, abc.minor);
    let handlers: Vec<usize> = body.exceptions.iter().map(|e| e.target).collect();
    let instructions = lumen::abc::opcodes::disassemble(&body.code, &handlers, dialect);
    let mut boundaries: std::collections::BTreeSet<usize> =
        instructions.iter().map(|ins| ins.offset).collect();
    boundaries.insert(body.code.len());
    instructions
        .iter()
        .flat_map(|ins| ins.targets())
        .any(|target| !boundaries.contains(&target))
}

/// The AST inspection state recorded for the fixture's `run` method.
fn run_body_state(movie: &Swf) -> lumen::abc::decomp::inspection::BodyState {
    let abc = first_abc_of(movie);
    lumen::abc::decomp::with_big_stack(|| {
        let ctx = lumen::abc::decomp::ctx::Ctx::new(&abc, lumen::abc::decomp::ctx::Config::default());
        let pack = lumen::abc::decomp::script::packs(&ctx, 0)
            .into_iter()
            .next()
            .expect("one class pack");
        lumen::abc::decomp::script::inspect_pack(&ctx, &pack, |ast| {
            ast.body_states()
                .find(|(body, _)| body.method == 3)
                .map(|(_, state)| state)
                .expect("run method converted")
        })
    })
}

#[test]
fn degraded_body_falls_back_in_auto_and_stays_as_only_in_as_tier() {
    let old = mid_instruction_jump_abc(4);
    let new = mid_instruction_jump_abc_deliberately_invalid(5);
    assert!(!run_disasm_fails(&old), "legal boundary target must not fail disassembly");
    assert!(run_disasm_fails(&new), "mid-instruction target must fail disassembly");
    assert_ne!(run_body_state(&old), run_body_state(&new), "only the damaged side degrades");
    fn changed_unit(report: &DiffReport) -> &Vec<lumen::diff::UnitDiff> {
        let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
            panic!("expected one modified script: {report:#?}");
        };
        units
    }

    // Auto: the damaged body decompiles degraded, so the view is p-code with a fallback
    // reason, and the run records it.
    let auto = diff_swfs(&old, &new, &scripts()).unwrap();
    let units = changed_unit(&auto);
    assert!(
        units[0].views.iter().any(|view| matches!(
            view.kind,
            CodeViewKind::NormalizedPcode | CodeViewKind::RawPcode
        )),
        "auto must fall back to a p-code view: {units:#?}"
    );
    assert!(
        units[0].views.iter().any(|view| view.fallback.is_some()),
        "the fallback reason must be recorded: {units:#?}"
    );
    assert!(auto.summary.fallback_to_pcode >= 1, "{auto:#?}");

    // As: no p-code view at all — the degraded method renders the unavailability placeholder.
    let as_opts = DiffOptions {
        script_mode: ScriptMode::As,
        ..scripts()
    };
    let as_report = diff_swfs(&old, &new, &as_opts).unwrap();
    let units = changed_unit(&as_report);
    assert_eq!(as_report.summary.fallback_to_pcode, 0, "{as_report:#?}");
    for unit in units {
        assert!(!unit.views.is_empty(), "{units:#?}");
        for view in &unit.views {
            assert_eq!(
                view.kind,
                CodeViewKind::As,
                "the As tier never renders p-code: {units:#?}"
            );
            assert!(view.fallback.is_none(), "{units:#?}");
            assert!(!view.hunks.is_empty(), "As tier must not emit empty hunks: {units:#?}");
        }
    }
    // The degraded method is still reported as a change; the unavailable placeholder renders.
    assert!(as_report.has_differences(), "{as_report:#?}");
    let as_text = hunk_text(&as_report);
    assert!(
        as_text.contains("// ActionScript unavailable"),
        "degraded body in As mode must render unavailability placeholder: {as_text}"
    );

    // Pcode: raw p-code verbatim, the report phase flips, and no decompilation warning is
    // needed to get there.
    let pcode_opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let pcode_report = diff_swfs(&old, &new, &pcode_opts).unwrap();
    assert_eq!(
        pcode_report.mode,
        lumen::diff::ReportMode::Pcode,
        "{pcode_report:#?}"
    );
    let units = changed_unit(&pcode_report);
    assert!(
        units[0]
            .views
            .iter()
            .all(|view| view.kind == CodeViewKind::RawPcode),
        "the pcode tier renders only raw p-code: {units:#?}"
    );
    assert!(
        pcode_report.summary.fallback_to_pcode == 0,
        "{pcode_report:#?}"
    );
}

fn two_renamed_classes_abc(first: (&str, &[u8]), second: (&str, &[u8])) -> Abc {
    let mut abc = Abc::empty();
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let run_name = pool::qname(&mut abc, package, "run");
    let mut class_traits = Vec::new();
    for (index, (name, code)) in [first, second].into_iter().enumerate() {
        let class_qname = pool::qname(&mut abc, package, name);
        let run = method(&mut abc, code);
        abc.instances.push(Instance {
            name: class_qname,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![Trait {
                name: run_name,
                attrs: 0,
                data: TraitData::Method {
                    disp_id: 0,
                    method: run,
                },
                metadata: vec![],
            }],
        });
        class_traits.push(Trait {
            name: class_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: index,
            },
            metadata: vec![],
        });
    }
    abc.scripts.push(Script {
        init: script_init,
        traits: class_traits,
    });
    abc
}

fn class_body(extras: &[u8]) -> Vec<u8> {
    let mut code = vec![0x20; 10];
    code.extend_from_slice(extras);
    code.push(0x48);
    code
}

#[test]
fn ambiguous_renames_choose_total_similarity_over_greedy() {
    let a = class_body(&[0x21, 0x26, 0x27, 0x29, 0x2a]);
    let b = class_body(&[0x21, 0x26, 0x27]);
    let c = class_body(&[0x21, 0x26, 0x27, 0x29]);
    let d = class_body(&[0x21, 0x29, 0x2a]);
    let score = |old_name: &str, old_body: &[u8], new_name: &str, new_body: &[u8]| -> u16 {
        let old = abc_swf(
            0,
            "main",
            &single_class_abc(old_name, 0, old_body, 0, 2, vec![], |_| {}),
        );
        let new = abc_swf(
            0,
            "main",
            &single_class_abc(new_name, 0, new_body, 0, 2, vec![], |_| {}),
        );
        let report = diff_swfs(&old, &new, &scripts()).unwrap();
        let scores: Vec<u16> = report
            .scripts
            .iter()
            .filter_map(|s| match &s.change {
                ScriptChange::Renamed { similarity_bps, .. } => Some(*similarity_bps),
                _ => None,
            })
            .collect();
        assert_eq!(scores.len(), 1, "{old_name}->{new_name}: {report:#?}");
        scores[0]
    };
    // Greedy takes the two best disjoint pairs, Alpha->Gamma + Beta->Delta;
    // swapping to Alpha->Delta + Beta->Gamma loses the best edge but raises the total.
    let alpha_gamma = score("Alpha", &a, "Gamma", &c);
    let alpha_delta = score("Alpha", &a, "Delta", &d);
    let beta_gamma = score("Beta", &b, "Gamma", &c);
    let beta_delta = score("Beta", &b, "Delta", &d);
    assert!(
        alpha_gamma > beta_gamma && beta_gamma > alpha_delta && alpha_delta > beta_delta,
        "{alpha_gamma} {beta_gamma} {alpha_delta} {beta_delta}"
    );
    assert!(
        beta_delta >= scripts().rename_threshold_bps,
        "both alternatives must be eligible: {beta_delta}"
    );
    assert!(
        alpha_delta + beta_gamma > alpha_gamma + beta_delta,
        "the alternative must be a strict total-score improvement: \
         {alpha_delta}+{beta_gamma} vs {alpha_gamma}+{beta_delta}"
    );

    let old = abc_swf(
        0,
        "main",
        &two_renamed_classes_abc(("Alpha", &a), ("Beta", &b)),
    );
    let new = abc_swf(
        0,
        "main",
        &two_renamed_classes_abc(("Gamma", &c), ("Delta", &d)),
    );
    let renamed_pairs = |report: &DiffReport| -> Vec<(String, String, u16)> {
        report
            .scripts
            .iter()
            .filter_map(|s| match &s.change {
                ScriptChange::Renamed {
                    old_key,
                    new_key,
                    similarity_bps,
                    ..
                } => Some((old_key.clone(), new_key.clone(), *similarity_bps)),
                _ => None,
            })
            .collect()
    };
    let forward = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        (
            forward.summary.added,
            forward.summary.removed,
            forward.summary.renamed
        ),
        (0, 0, 2),
        "{forward:#?}"
    );
    assert_eq!(forward.scripts.len(), 2, "{forward:#?}");
    let pairs = renamed_pairs(&forward);
    assert!(
        pairs.contains(&("demo.Alpha".into(), "demo.Delta".into(), alpha_delta)),
        "{pairs:?}"
    );
    assert!(
        pairs.contains(&("demo.Beta".into(), "demo.Gamma".into(), beta_gamma)),
        "{pairs:?}"
    );

    let reverse = diff_swfs(&new, &old, &scripts()).unwrap();
    assert_eq!(
        (
            reverse.summary.added,
            reverse.summary.removed,
            reverse.summary.renamed
        ),
        (0, 0, 2),
        "{reverse:#?}"
    );
    assert_eq!(reverse.scripts.len(), 2, "{reverse:#?}");
    let pairs = renamed_pairs(&reverse);
    assert!(
        pairs.contains(&("demo.Delta".into(), "demo.Alpha".into(), alpha_delta)),
        "{pairs:?}"
    );
    assert!(
        pairs.contains(&("demo.Gamma".into(), "demo.Beta".into(), beta_gamma)),
        "{pairs:?}"
    );
}

fn trapped_return_byte(value: u8) -> Vec<u8> {
    // getlocal0; pushscope; pushtrue; iftrue +3; pushbyte 99; pop; pushbyte <value>; returnvalue
    vec![
        0xd0, 0x30, 0x26, 0x11, 0x03, 0x00, 0x00, 0x24, 99, 0x29, 0x24, value, 0x48,
    ]
}

fn clean_return_byte(value: u8) -> Vec<u8> {
    // getlocal0; pushscope; pushbyte <value>; returnvalue
    vec![0xd0, 0x30, 0x24, value, 0x48]
}

fn closure_trap_abc(closure_code: &[u8]) -> Abc {
    single_class_abc(
        "TrapBox",
        0,
        &[0xd0, 0x30, 0x40, 0x04, 0x48],
        0,
        2,
        vec![],
        |abc| {
            let closure_idx = method(abc, closure_code);
            assert_eq!(closure_idx, 4);
        },
    )
}

#[test]
fn deobfuscate_eliminates_trap_differences_in_methods_and_closures() {
    let clean_method = abc_swf(
        0,
        "main",
        &single_class_abc("TrapDemo", 0, &clean_return_byte(42), 0, 2, vec![], |_| {}),
    );
    let trapped_method = abc_swf(
        0,
        "main",
        &single_class_abc("TrapDemo", 0, &trapped_return_byte(42), 0, 2, vec![], |_| {}),
    );
    let semantic_change = abc_swf(
        0,
        "main",
        &single_class_abc("TrapDemo", 0, &clean_return_byte(43), 0, 2, vec![], |_| {}),
    );

    let baseline = diff_swfs(&trapped_method, &clean_method, &scripts()).unwrap();
    assert_eq!(baseline.summary.modified, 1, "{baseline:#?}");

    for mode in [ScriptMode::Auto, ScriptMode::Pcode] {
        let opts = DiffOptions {
            deobfuscate: true,
            script_mode: mode,
            ..scripts()
        };
        let deobf = diff_swfs(&trapped_method, &clean_method, &opts).unwrap();
        assert!(deobf.is_complete(), "{mode:?}: {deobf:#?}");
        assert!(!deobf.has_differences(), "{mode:?}: {deobf:#?}");

        let reverse = diff_swfs(&clean_method, &trapped_method, &opts).unwrap();
        assert!(reverse.is_complete(), "{mode:?}: {reverse:#?}");
        assert!(!reverse.has_differences(), "{mode:?}: {reverse:#?}");

        let real_edit = diff_swfs(&trapped_method, &semantic_change, &opts).unwrap();
        assert_eq!(real_edit.summary.modified, 1, "{mode:?}: {real_edit:#?}");
    }

    // Nested closures inside a static method must be deobfuscated symmetrically too.
    let clean_closure = abc_swf(0, "main", &closure_trap_abc(&clean_return_byte(42)));
    let trapped_closure = abc_swf(0, "main", &closure_trap_abc(&trapped_return_byte(42)));
    let baseline = diff_swfs(&trapped_closure, &clean_closure, &scripts()).unwrap();
    assert_eq!(baseline.summary.modified, 1, "{baseline:#?}");

    for mode in [ScriptMode::Auto, ScriptMode::Pcode] {
        let opts = DiffOptions {
            deobfuscate: true,
            script_mode: mode,
            ..scripts()
        };
        let deobf = diff_swfs(&trapped_closure, &clean_closure, &opts).unwrap();
        assert!(deobf.is_complete(), "{mode:?}: {deobf:#?}");
        assert!(!deobf.has_differences(), "{mode:?}: {deobf:#?}");
    }
}

#[test]
fn deobfuscate_respects_untrusted_and_shared_abc_gating() {
    let trapped_abc =
        single_class_abc("GatedDemo", 0, &trapped_return_byte(42), 0, 2, vec![], |_| {});
    let clean_abc =
        single_class_abc("GatedDemo", 0, &clean_return_byte(42), 0, 2, vec![], |_| {});

    let trusted_trapped = abc_swf(0, "main", &trapped_abc);
    let mut untrusted_trapped = abc_swf(0, "main", &trapped_abc);
    let tag = &mut untrusted_trapped.timeline.tags[0];
    tag.declared_len = Some(tag.body.len() as u32 + 1);
    let trusted_clean = abc_swf(0, "main", &clean_abc);

    for mode in [ScriptMode::Auto, ScriptMode::Pcode] {
        let opts = DiffOptions {
            deobfuscate: true,
            script_mode: mode,
            ..scripts()
        };

        // Shared ABC bytes where one side has untrusted coverage: neither side rewrites the
        // shared unique ABC, so both paths stay aligned with no phantom script differences.
        for report in [
            diff_swfs(&untrusted_trapped, &trusted_trapped, &opts).unwrap(),
            diff_swfs(&trusted_trapped, &untrusted_trapped, &opts).unwrap(),
        ] {
            assert!(!report.is_complete(), "{mode:?}: {report:#?}");
            assert!(report.scripts.is_empty(), "{mode:?}: {report:#?}");
            assert_eq!(report.summary.modified, 0, "{mode:?}: {report:#?}");
            assert!(
                report.incomplete.iter().any(|i| i.reason.contains("coverage")),
                "{mode:?}: {report:#?}"
            );
        }

        // Distinct ABCs where the trapped side has untrusted coverage: the untrusted side stays
        // un-deobfuscated in both p-code and AST inspection, so the trap remains visible.
        for report in [
            diff_swfs(&untrusted_trapped, &trusted_clean, &opts).unwrap(),
            diff_swfs(&trusted_clean, &untrusted_trapped, &opts).unwrap(),
        ] {
            assert!(!report.is_complete(), "{mode:?}: {report:#?}");
            assert_eq!(report.summary.modified, 1, "{mode:?}: {report:#?}");
        }

        // Shared unique ABC across two tags where one occurrence is untrusted: the trusted copy
        // sharing the same unique ABC must NOT be deobfuscated either, keeping p-code and AST
        // inspection gating identical.
        let mut shared_old = swf(vec![
            abc_tag(0, "first", &trapped_abc),
            abc_tag(0, "second", &trapped_abc),
        ]);
        let second_tag = &mut shared_old.timeline.tags[1];
        second_tag.declared_len = Some(second_tag.body.len() as u32 + 1);
        let shared_new = swf(vec![
            abc_tag(0, "first", &clean_abc),
            abc_tag(0, "second", &trapped_abc),
        ]);
        let shared_report = diff_swfs(&shared_old, &shared_new, &opts).unwrap();
        assert!(!shared_report.is_complete(), "{mode:?}: {shared_report:#?}");
        assert_eq!(
            shared_report.summary.modified, 1,
            "{mode:?}: {shared_report:#?}"
        );
        assert_eq!(
            shared_report.scripts.len(),
            1,
            "only the `first` tag differs; `second` shares the ungated ABC cleanly: {mode:?}: {shared_report:#?}"
        );
    }
}

// -- AS3: a generated temp must not capture a real lexical binding's spelling -------------------

/// `pushbyte 1; setlocal2; getlocal2; <second>; newarray 2; returnvalue`: the `run` method of
/// `single_class_abc` binds a temp register 2 and then builds `[_loc2_, <second>]`. `local1` is a
/// real lexical binding reached through `getlex`; only that second array element differs between
/// the two movies.
fn as3_register_vs_lexical_abc(second_is_lexical: bool) -> Swf {
    let abc = single_class_abc("Example", 1, &[], 0, 2, vec![], |abc| {
        let package = pool::ns(abc, ns_kind::PACKAGE, "");
        let lexical = pool::qname(abc, package, "local1");
        let mut code = vec![0x24, 0x01, 0xD6, 0xD2]; // pushbyte 1; setlocal2; getlocal2
        if second_is_lexical {
            code.push(0x60); // getlex
            code.extend(u30(lexical));
        } else {
            code.push(0xD2); // getlocal2
        }
        code.extend([0x56, 0x02, 0x48]); // newarray 2; returnvalue
        abc.bodies[3].code = code;
        // The name is only carried in the ABC when the flag advertises it.
        let name = pool::str_id(abc, "local0");
        abc.methods[3].param_names = vec![name];
        abc.methods[3].flags |= lumen::abc::method_flags::HAS_PARAM_NAMES;
    });
    abc_swf(0, "main", &abc)
}

/// The ABC `u30` operand encoding: seven-bit groups, least significant first, with a
/// continuation bit on every group but the last.
fn u30(value: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = value;
    loop {
        let mut byte = (rest & 0x7f) as u8;
        rest >>= 7;
        if rest != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if rest == 0 {
            return out;
        }
    }
}

#[test]
fn as3_temp_register_does_not_capture_a_lexical_binding_name() {
    // The temp register 2 and the `getlex local1` binding print in the same body. Naming the temp
    // `local1` would make `[_loc2_, _loc2_]` and `[_loc2_, local1]` normalize to the same text and
    // hide the switch from a local register to an outer binding.
    let old = as3_register_vs_lexical_abc(false);
    let new = as3_register_vs_lexical_abc(true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert!(changed_body(&report), "{report:#?}");
    let shown = script_hunk_lines(&report);
    assert!(
        shown.iter().any(|line| line == "+ return [local2,local1];"),
        "the lexical read must survive as a real edit: {shown:#?}"
    );
    assert!(
        shown.iter().any(|line| line == "- return [local1,local1];"),
        "the temp read must keep its own generated name: {shown:#?}"
    );
}

// -- Propagation & script-initializer global slot regressions -------------------------------

/// A closure two `newfunction` hops away (`script method -> C -> G`) whose creator chain is
/// completed by a second script (`method -> D -> C -> G`): when `C` turns ambiguous, the
/// grandchild `G` must lose the stale single-script attribution, or a reorder of script A's
/// automatic class slots is silently folded while `G` reads `getglobalslot 1`.
fn deep_propagation_abc(reverse_second: bool) -> Swf {
    let mut abc = Abc::empty();
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "pkg");
    // getglobalslot 1; returnvoid
    let g = method(&mut abc, &[0x6e, 1, 0x48]);
    let c = method(&mut abc, &[0x40, g as u8, 0x48]);
    let d = method(&mut abc, &[0x40, c as u8, 0x48]);
    let run_qname = pool::qname(&mut abc, package, "run");
    for j in 0..2 {
        let init = method(&mut abc, &[0x47]);
        let mut traits = Vec::new();
        for k in 0..2 {
            let name = pool::qname(&mut abc, package, &format!("Class{j}{k}"));
            let iinit = method(&mut abc, &[0x47]);
            let cinit = method(&mut abc, &[0x47]);
            let class = abc.classes.len();
            abc.instances.push(Instance {
                name,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![],
                iinit,
                traits: vec![],
            });
            let mut methods = Vec::new();
            if k == 0 {
                let target = if j == 0 { c } else { d };
                let m = method(&mut abc, &[0x40, target as u8, 0x48]);
                methods.push(Trait {
                    name: run_qname,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: m,
                    },
                    metadata: vec![],
                });
            }
            abc.classes.push(Class {
                cinit,
                traits: methods,
            });
            traits.push(Trait {
                name,
                attrs: 0,
                data: TraitData::Class {
                    slot_id: 0,
                    class,
                },
                metadata: vec![],
            });
        }
        if reverse_second && j == 1 {
            traits.reverse();
        }
        abc.scripts.push(Script { init, traits });
    }
    swf(vec![support::do_abc2_tag_from_abc(0, b"", &abc)])
}

#[test]
fn ambiguous_intermediate_two_hops_up_stops_the_script_slot_fold() {
    // Reordering the second script's class traits swaps its automatic class ids 1 <-> 2. The
    // grandchild closure `G` reads global slot 1 through an ambiguous chain, so the swap must
    // surface instead of being folded as layout noise.
    let old = deep_propagation_abc(false);
    let new = deep_propagation_abc(true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        report.scripts.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(),
        ["pkg.Class10", "pkg.Class11"],
        "{report:#?}"
    );
    let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
        panic!("expected Modified Class10: {report:#?}");
    };
    assert!(units.is_empty(), "{units:#?}");
    assert_eq!(structure.len(), 1, "{structure:#?}");
    assert_eq!(structure[0].field, "trait Class10 [pkg] (class)", "{structure:#?}");
    assert!(
        structure[0].old.contains("[slot 1]") && structure[0].new.contains("[slot 2]"),
        "{structure:#?}"
    );
    let ScriptChange::Modified { structure, units } = &report.scripts[1].change else {
        panic!("expected Modified Class11: {report:#?}");
    };
    assert!(units.is_empty(), "{units:#?}");
    assert_eq!(structure.len(), 1, "{structure:#?}");
    assert_eq!(structure[0].field, "trait Class11 [pkg] (class)", "{structure:#?}");
    assert!(
        structure[0].old.contains("[slot 2]") && structure[0].new.contains("[slot 1]"),
        "{structure:#?}"
    );
    assert_eq!(report.summary.modified, 2, "{report:#?}");
    assert_eq!(report.summary.non_semantic_suppressed, 0, "{report:#?}");
    assert_no_empty_hunks(&report);
}

/// A script initializer reads script slots through `getlocal0` (`this` *is* the global object):
/// `getlocal0; getlocal0; getslot 1; setslot 3; returnvoid`. Swapping the two automatic class
/// traits must be reported; when the initializer's read follows the id synchronously the
/// normalized views agree and the reorder stays quiet.
fn initializer_getslot_abc(read_slot: usize, reverse: bool) -> Swf {
    let mut abc = Abc::empty();
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "pkg");
    let output = pool::qname(&mut abc, package, "output");
    // getlocal0; getlocal0; getslot <read_slot>; setslot 3; returnvoid
    let init = method(&mut abc, &[0xd0, 0xd0, 0x6c, read_slot as u8, 0x6d, 3, 0x47]);
    let mut traits = Vec::new();
    for k in 0..2 {
        let name = pool::qname(&mut abc, package, &format!("Class{k}"));
        let iinit = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let class = abc.classes.len();
        abc.instances.push(Instance {
            name,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![],
        });
        traits.push(Trait {
            name,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class,
            },
            metadata: vec![],
        });
    }
    traits.push(Trait {
        name: output,
        attrs: 0,
        data: TraitData::Slot {
            slot_id: 3,
            type_name: 0,
            value: None,
        },
        metadata: vec![],
    });
    if reverse {
        traits.reverse();
    }
    abc.scripts.push(Script { init, traits });
    swf(vec![support::do_abc2_tag_from_abc(0, b"", &abc)])
}

#[test]
fn initializer_local0_getslot_exposes_a_swapped_class_id_and_stays_quiet_in_sync() {
    // Swap only the class order: automatic ids 1 <-> 2 move while the initializer keeps reading
    // `getslot 1`, so the read now names the other class — a real difference.
    let old = initializer_getslot_abc(1, false);
    let new = initializer_getslot_abc(1, true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    assert_eq!(report.scripts[0].key, "<script initializer>", "{report:#?}");
    let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
        panic!("expected Modified script initializer: {report:#?}");
    };
    assert!(structure.is_empty(), "{structure:#?}");
    assert_eq!(units.len(), 1, "{units:#?}");
    assert_eq!(units[0].name, "script initializer", "{units:#?}");
    assert_eq!(
        units[0].verdict,
        SemanticVerdict::Changed { signature: false, metadata: false, body: true },
        "{units:#?}"
    );
    assert_eq!(units[0].views.len(), 1, "{units:#?}");
    assert_eq!(units[0].views[0].kind, CodeViewKind::NormalizedPcode, "{units:#?}");
    let lines: Vec<(char, &str)> = units[0].views[0]
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .map(|l| match l {
            DiffLine::Context(t) => (' ', t.as_str()),
            DiffLine::Delete(t) => ('-', t.as_str()),
            DiffLine::Insert(t) => ('+', t.as_str()),
        })
        .collect();
    assert!(
        lines.contains(&(' ', "getlocal this"))
            && lines.contains(&('-', "getslot slot<QName(PackageNamespace(\"pkg\"),\"Class0\")>"))
            && lines.contains(&('+', "getslot slot<QName(PackageNamespace(\"pkg\"),\"Class1\")>")),
        "{lines:?}"
    );
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert_no_empty_hunks(&report);

    // A read that follows the id synchronously (`getslot 1` on the side whose class took
    // id 1 in both layouts) renders the same normalized text and must stay quiet.
    let old = initializer_getslot_abc(1, false);
    let new = initializer_getslot_abc(2, true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(!report.has_differences(), "{report:#?}");
    assert!(report.scripts.is_empty(), "{report:#?}");
    assert_eq!(
        (report.summary.added, report.summary.removed, report.summary.modified, report.summary.renamed),
        (0, 0, 0, 0),
        "{report:#?}"
    );
}

#[test]
fn class_private_namespace_release_strip_does_not_split_members() {
    let make = |release_stripped: bool, helper_val: u8| {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let helper_body = method(&mut abc, &[0x24, helper_val, 0x48]);
        let on_event_body = method(&mut abc, &[0x47]);

        let pkg_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "pkg");
        let cls_qname = pool::qname(&mut abc, pkg_ns, "Foo");

        let priv_ns = if release_stripped {
            // Add unrelated preceding PrivateNamespace(null) entries so the raw ordinal shifts.
            abc.constants
                .namespaces
                .push(lumen::abc::Namespace { kind: ns_kind::PRIVATE, name: 0 });
            abc.constants
                .namespaces
                .push(lumen::abc::Namespace { kind: ns_kind::PRIVATE, name: 0 });
            abc.constants
                .namespaces
                .push(lumen::abc::Namespace { kind: ns_kind::PRIVATE, name: 0 });
            abc.constants.namespaces.len() - 1
        } else {
            pool::ns(&mut abc, ns_kind::PRIVATE, "pkg:Foo")
        };

        let helper_qname = pool::qname(&mut abc, priv_ns, "helper");
        let on_event_qname = pool::qname(&mut abc, priv_ns, "onEvent");
        let state_qname = pool::qname(&mut abc, priv_ns, "_state");

        abc.instances.push(Instance {
            name: cls_qname,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![
                Trait {
                    name: state_qname,
                    attrs: 0,
                    data: TraitData::Slot {
                        slot_id: 0,
                        type_name: 0,
                        value: None,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: helper_qname,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: helper_body,
                    },
                    metadata: vec![],
                },
            ],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![Trait {
                name: on_event_qname,
                attrs: 0,
                data: TraitData::Method {
                    disp_id: 0,
                    method: on_event_body,
                },
                metadata: vec![],
            }],
        });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls_qname,
                attrs: 0,
                data: TraitData::Class {
                    slot_id: 0,
                    class: 0,
                },
                metadata: vec![],
            }],
        });
        abc_swf(0, "main", &abc)
    };

    // Identical logic with named vs release-stripped PrivateNamespace(null,"2") stays completely quiet.
    let named = make(false, 1);
    let stripped_same = make(true, 1);
    let quiet = diff_swfs(&named, &stripped_same, &scripts()).unwrap();
    assert!(!quiet.has_differences(), "{quiet:#?}");
    let quiet_rev = diff_swfs(&stripped_same, &named, &scripts()).unwrap();
    assert!(!quiet_rev.has_differences(), "{quiet_rev:#?}");

    // When `helper` actually changes alongside release stripping, it pairs cleanly as Changed
    // with zero Removed/Added method splits and zero Removed/Added structure splits.
    let stripped_changed = make(true, 2);
    let report = diff_swfs(&named, &stripped_changed, &scripts()).unwrap();
    assert!(report.has_differences(), "{report:#?}");
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    let ScriptChange::Modified { structure, units, .. } = &report.scripts[0].change else {
        panic!("expected Modified script, got {report:#?}");
    };
    assert!(structure.is_empty(), "private slot should not split: {structure:#?}");
    assert_eq!(units.len(), 1, "only changed helper should appear: {units:#?}");
    assert_eq!(units[0].name, "helper");
    assert!(
        matches!(units[0].verdict, SemanticVerdict::Changed { body: true, .. }),
        "{units:#?}"
    );
    assert_no_empty_hunks(&report);

    // Strict p-code mode still exposes the raw namespace spelling change.
    let strict = diff_swfs(
        &named,
        &stripped_same,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    assert_eq!(strict.scripts.len(), 1, "{strict:#?}");
    assert_eq!(strict.scripts[0].key, "pkg.Foo", "{strict:#?}");
    assert_eq!(strict.mode, lumen::diff::ReportMode::Pcode, "{strict:#?}");
    let ScriptChange::Modified { structure, units } = &strict.scripts[0].change else {
        panic!("expected Modified pkg.Foo: {strict:#?}");
    };
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert_eq!(strict.summary.modified, 1, "{strict:#?}");
    assert_eq!(strict.summary.non_semantic_suppressed, 0, "{strict:#?}");
    assert!(
        structure.iter().any(|field| {
            field.field.contains("pkg_Foo")
                && field.old.contains("PrivateNamespace(\"pkg:Foo\")")
                && field.new.is_empty()
        }) && structure.iter().any(|field| {
            field.field.contains("PrivateNamespace(null,\"2\")")
                && field.old.is_empty()
                && field.new.contains("PrivateNamespace(null,\"2\")")
        }),
        "strict p-code must expose the raw namespace spelling change: {structure:#?}"
    );
    assert!(
        units
            .iter()
            .any(|u| u.name == r#"PrivateNamespace("pkg:Foo")::helper"#
                && u.verdict == SemanticVerdict::Removed
                && u.views.iter().all(|v| v.kind == CodeViewKind::RawPcode)
                && u.views.iter().any(|v| v.hunks.iter().any(|h| !h.lines.is_empty())))
            && units.iter().any(|u| u.name == r#"PrivateNamespace(null,"2")::helper"#
                && u.verdict == SemanticVerdict::Added
                && u.views.iter().all(|v| v.kind == CodeViewKind::RawPcode)
                && u.views.iter().any(|v| v.hunks.iter().any(|h| !h.lines.is_empty()))),
        "removed and added raw helper units must carry non-empty hunks: {units:#?}"
    );
    assert_no_empty_hunks(&strict);
}

#[test]
fn closure_empty_method_name_does_not_trigger_normalized_pcode_in_auto_mode() {
    let make = |empty_string_name: bool, ret_val: u8| {
        let mut abc = Abc::empty();
        let pkg_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let cls_qname = pool::qname(&mut abc, pkg_ns, "Demo");
        let run_qname = pool::qname(&mut abc, pkg_ns, "run");
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let closure = method(&mut abc, &[0x24, ret_val, 0x48]);
        if empty_string_name {
            let empty_idx = abc.constants.strings.len();
            assert!(empty_idx > 0);
            abc.constants.strings.push(String::new());
            abc.methods[closure].name = empty_idx;
        }
        // newfunction <closure>; returnvalue
        let run = method(&mut abc, &[0x40, closure as u8, 0x48]);

        abc.instances.push(Instance {
            name: cls_qname,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![Trait {
                name: run_qname,
                attrs: 0,
                data: TraitData::Method {
                    disp_id: 0,
                    method: run,
                },
                metadata: vec![],
            }],
        });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls_qname,
                attrs: 0,
                data: TraitData::Class {
                    slot_id: 0,
                    class: 0,
                },
                metadata: vec![],
            }],
        });
        abc_swf(0, "main", &abc)
    };

    // Identical closure differing only in m.name == 0 vs m.name == "" produces no diff in auto mode.
    let absent_name = make(false, 1);
    let empty_name = make(true, 1);
    let quiet = diff_swfs(&absent_name, &empty_name, &scripts()).unwrap();
    assert!(!quiet.has_differences(), "{quiet:#?}");
    let quiet_rev = diff_swfs(&empty_name, &absent_name, &scripts()).unwrap();
    assert!(!quiet_rev.has_differences(), "{quiet_rev:#?}");

    // Strict p-code mode still distinguishes absent (0) from empty string ("").
    let strict = diff_swfs(
        &absent_name,
        &empty_name,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    assert_eq!(strict.scripts.len(), 1, "{strict:#?}");
    assert_eq!(strict.scripts[0].key, "demo.Demo", "{strict:#?}");
    assert_eq!(strict.mode, lumen::diff::ReportMode::Pcode, "{strict:#?}");
    let ScriptChange::Modified { structure, units } = &strict.scripts[0].change else {
        panic!("expected Modified demo.Demo: {strict:#?}");
    };
    assert!(structure.is_empty(), "{structure:#?}");
    assert_eq!(units.len(), 1, "{units:#?}");
    assert_eq!(units[0].name, "static run", "{units:#?}");
    assert_eq!(
        units[0].verdict,
        SemanticVerdict::Changed { signature: false, metadata: false, body: true },
        "{units:#?}"
    );
    assert_eq!(units[0].views.len(), 1, "{units:#?}");
    assert_eq!(units[0].views[0].kind, CodeViewKind::RawPcode, "{units:#?}");
    let strict_lines: Vec<(char, &str)> = units[0].views[0]
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .map(|l| match l {
            DiffLine::Context(t) => (' ', t.as_str()),
            DiffLine::Delete(t) => ('-', t.as_str()),
            DiffLine::Insert(t) => ('+', t.as_str()),
        })
        .collect();
    assert!(
        strict_lines.contains(&('-', "referenced method 0 () -> * [flags 00]"))
            && strict_lines.contains(&('+', "referenced method 0 \"\" () -> * [flags 00]")),
        "strict p-code must distinguish absent from empty closure names: {strict_lines:?}"
    );
    assert_eq!(strict.summary.modified, 1, "{strict:#?}");
    assert_eq!(strict.summary.non_semantic_suppressed, 0, "{strict:#?}");
    assert_no_empty_hunks(&strict);

    // When a closure body also has a real semantic change alongside m.name 0 -> "", auto mode
    // stays on ActionScript and does not trigger semantic_pcode_only / NormalizedPcode.
    let empty_name_changed = make(true, 2);
    let changed = diff_swfs(&absent_name, &empty_name_changed, &scripts()).unwrap();
    assert!(changed.has_differences(), "{changed:#?}");
    let ScriptChange::Modified { units, .. } = &changed.scripts[0].change else {
        panic!("expected Modified script, got {changed:#?}");
    };
    assert_eq!(units.len(), 1, "{units:#?}");
    assert!(
        units[0]
            .views
            .iter()
            .any(|v| v.kind == CodeViewKind::As),
        "{units:#?}"
    );
    assert!(
        units[0]
            .views
            .iter()
            .all(|v| v.kind != CodeViewKind::NormalizedPcode),
        "empty method name must not trigger NormalizedPcode in auto mode: {units:#?}"
    );
    assert_no_empty_hunks(&changed);
}

#[test]
fn script_file_private_helper_class_release_strip_does_not_split() {
    let make = |release_stripped: bool, helper_val: u8| {
        let mut abc = Abc::empty();
        let pkg_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "pkg");
        let host_prot_ns = pool::ns(&mut abc, ns_kind::PROTECTED, "pkg:Host");
        let helper_prot_ns = pool::ns(
            &mut abc,
            ns_kind::PROTECTED,
            if release_stripped { "Host.as$472:Helper" } else { "Host.as$482:Helper" },
        );

        let (script_priv_ns, helper_priv_ns) = if release_stripped {
            // Add unrelated preceding PrivateNamespace(null) entries so pool ordinals shift.
            for _ in 0..3 {
                abc.constants
                    .namespaces
                    .push(lumen::abc::Namespace { kind: ns_kind::PRIVATE, name: 0 });
            }
            let s_ns = abc.constants.namespaces.len();
            abc.constants
                .namespaces
                .push(lumen::abc::Namespace { kind: ns_kind::PRIVATE, name: 0 });
            let h_ns = abc.constants.namespaces.len();
            abc.constants
                .namespaces
                .push(lumen::abc::Namespace { kind: ns_kind::PRIVATE, name: 0 });
            (s_ns, h_ns)
        } else {
            (
                pool::ns(&mut abc, ns_kind::PRIVATE, "Host.as$482"),
                pool::ns(&mut abc, ns_kind::PRIVATE, "Host.as$482:Helper"),
            )
        };

        let host_qname = pool::qname(&mut abc, pkg_ns, "Host");
        let helper_qname = pool::qname(&mut abc, script_priv_ns, "Helper");
        let holder_slot_qname = pool::qname(&mut abc, host_prot_ns, "m_helper");
        let flag_qname = pool::qname(&mut abc, helper_priv_ns, "_flag");
        let on_loaded_qname = pool::qname(&mut abc, helper_priv_ns, "onLoaded");
        let pub_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "");
        let run_qname = pool::qname(&mut abc, pub_ns, "run");

        let script_init = method(&mut abc, &[0x47]);
        let host_cinit = method(&mut abc, &[0x47]);
        let host_iinit = method(&mut abc, &[0x47]);
        let helper_cinit = method(&mut abc, &[0x47]);
        let helper_iinit = method(&mut abc, &[0x47]);
        let helper_on_loaded = method(&mut abc, &[0x24, helper_val, 0x48]);
        let helper_run = method(&mut abc, &[0x47]);

        abc.instances = vec![
            Instance {
                name: host_qname,
                super_name: 0,
                flags: lumen::abc::instance_flags::PROTECTED_NS,
                protected_ns: host_prot_ns,
                interfaces: vec![],
                iinit: host_iinit,
                traits: vec![Trait {
                    name: holder_slot_qname,
                    attrs: 0,
                    data: TraitData::Slot {
                        slot_id: 0,
                        type_name: helper_qname,
                        value: None,
                    },
                    metadata: vec![],
                }],
            },
            Instance {
                name: helper_qname,
                super_name: 0,
                flags: lumen::abc::instance_flags::PROTECTED_NS,
                protected_ns: helper_prot_ns,
                interfaces: vec![],
                iinit: helper_iinit,
                traits: vec![
                    Trait {
                        name: flag_qname,
                        attrs: 0,
                        data: TraitData::Slot {
                            slot_id: 0,
                            type_name: 0,
                            value: None,
                        },
                        metadata: vec![],
                    },
                    Trait {
                        name: on_loaded_qname,
                        attrs: 0,
                        data: TraitData::Method {
                            disp_id: 0,
                            method: helper_on_loaded,
                        },
                        metadata: vec![],
                    },
                    Trait {
                        name: run_qname,
                        attrs: 0,
                        data: TraitData::Method {
                            disp_id: 0,
                            method: helper_run,
                        },
                        metadata: vec![],
                    },
                ],
            },
        ];
        abc.classes = vec![
            Class {
                cinit: host_cinit,
                traits: vec![],
            },
            Class {
                cinit: helper_cinit,
                traits: vec![],
            },
        ];
        abc.scripts = vec![Script {
            init: script_init,
            traits: vec![
                Trait {
                    name: host_qname,
                    attrs: 0,
                    data: TraitData::Class {
                        slot_id: 0,
                        class: 0,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: helper_qname,
                    attrs: 0,
                    data: TraitData::Class {
                        slot_id: 0,
                        class: 1,
                    },
                    metadata: vec![],
                },
            ],
        }];
        abc_swf(0, "main", &abc)
    };

    // Identical helper class with debug vs release-stripped script + member private namespaces
    // stays completely quiet and symmetric.
    let debug = make(false, 1);
    let release_same = make(true, 1);
    let quiet = diff_swfs(&debug, &release_same, &scripts()).unwrap();
    assert!(!quiet.has_differences(), "{quiet:#?}");
    let quiet_rev = diff_swfs(&release_same, &debug, &scripts()).unwrap();
    assert!(!quiet_rev.has_differences(), "{quiet_rev:#?}");

    // When helper's `onLoaded` body actually changes alongside release stripping, only that
    // single unit reports Changed — zero Removed/Added helper class or structure splits.
    let release_changed = make(true, 2);
    let report = diff_swfs(&debug, &release_changed, &scripts()).unwrap();
    assert!(report.has_differences(), "{report:#?}");
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    let ScriptChange::Modified { structure, units, .. } = &report.scripts[0].change else {
        panic!("expected Modified script, got {report:#?}");
    };
    assert!(structure.is_empty(), "helper class structure must not split: {structure:#?}");
    assert_eq!(units.len(), 1, "only changed helper method should appear: {units:#?}");
    assert!(units[0].name.ends_with("::Helper.onLoaded"), "{units:#?}");
    assert!(
        matches!(units[0].verdict, SemanticVerdict::Changed { body: true, .. }),
        "{units:#?}"
    );
    assert_no_empty_hunks(&report);

    // Strict p-code mode still exposes the raw namespace spelling difference.
    let strict = diff_swfs(
        &debug,
        &release_same,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    assert_eq!(strict.scripts.len(), 1, "{strict:#?}");
    assert_eq!(strict.scripts[0].key, "pkg.Host", "{strict:#?}");
    assert_eq!(strict.mode, lumen::diff::ReportMode::Pcode, "{strict:#?}");
    let ScriptChange::Modified { structure, units } = &strict.scripts[0].change else {
        panic!("expected Modified pkg.Host: {strict:#?}");
    };
    assert_eq!(strict.summary.modified, 1, "{strict:#?}");
    assert_eq!(strict.summary.non_semantic_suppressed, 0, "{strict:#?}");
    assert!(
        structure.iter().any(|f| {
            f.field.contains("PrivateNamespace(\"Host.as$482\")::Helper.class flags")
                && f.old == "0x08" && f.new.is_empty()
        }) && structure.iter().any(|f| {
            f.field.contains("PrivateNamespace(null,\"3\")::Helper.class flags")
                && f.old.is_empty() && f.new == "0x08"
        }),
        "strict p-code must expose the raw private namespace rewrite: {structure:#?}"
    );
    assert!(
        units.iter().any(|u| u.name.contains("Host.as$482")
            && u.verdict == SemanticVerdict::Removed
            && u.views.iter().all(|v| v.kind == CodeViewKind::RawPcode)
            && u.views.iter().any(|v| v.hunks.iter().any(|h| !h.lines.is_empty())))
            && units.iter().any(|u| u.name.contains("null,\"3\"")
                && u.verdict == SemanticVerdict::Added
                && u.views.iter().all(|v| v.kind == CodeViewKind::RawPcode)
                && u.views.iter().any(|v| v.hunks.iter().any(|h| !h.lines.is_empty()))),
        "raw namespace units must carry non-empty hunks: {units:#?}"
    );
    assert_no_empty_hunks(&strict);
}

// -- S01 (R02 & R03): callmethod dispatch-id swap, invalidation, and synchronized renumber --

#[test]
fn callmethod_dispatch_swap_invalidation_and_synchronized_renumber() {
    let make = |disp_a: usize, disp_b: usize, call_disp: u8| -> Swf {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let m_a = method(&mut abc, &[0x24, 1, 0x48]);
        let m_b = method(&mut abc, &[0x24, 2, 0x48]);
        // caller: getlocal0; callmethod <call_disp>, 0; returnvalue
        let caller = method(&mut abc, &[0xd0, 0x43, call_disp, 0x00, 0x48]);
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let cls = pool::qname(&mut abc, pkg, "Dispatch");
        let name_a = pool::qname(&mut abc, pkg, "alpha");
        let name_b = pool::qname(&mut abc, pkg, "beta");
        let name_caller = pool::qname(&mut abc, pkg, "caller");
        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![
                Trait {
                    name: name_a,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: disp_a,
                        method: m_a,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: name_b,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: disp_b,
                        method: m_b,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: name_caller,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: caller,
                    },
                    metadata: vec![],
                },
            ],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![],
        });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class {
                    slot_id: 0,
                    class: 0,
                },
                metadata: vec![],
            }],
        });
        abc_swf(0, "main", &abc)
    };

    let base = make(5, 6, 5);
    // R02: alpha/beta disp_ids swap (5 <-> 6) while caller still calls disp_id 5.
    let swapped = make(6, 5, 5);
    // R03: alpha moves from disp_id 5 -> 7 while caller still calls disp_id 5 (now dangling).
    let invalidated = make(7, 6, 5);
    // Control: alpha/beta disp_ids swap (5 <-> 6) AND caller updates 5 -> 6 (still calls alpha).
    let synced = make(6, 5, 6);

    for (label, target) in [("R02_swap", &swapped), ("R03_invalidated", &invalidated)] {
        for mode in [ScriptMode::Auto, ScriptMode::As] {
            let opts = DiffOptions {
                script_mode: mode,
                ..scripts()
            };
            let forward = diff_swfs(&base, target, &opts).unwrap();
            assert!(forward.has_differences(), "{label}/{mode:?}: {forward:#?}");
            let ScriptChange::Modified { units, .. } = &forward.scripts[0].change else {
                panic!("{label}/{mode:?}: {forward:#?}");
            };
            assert!(
                units.iter().any(|u| u.name.ends_with("caller")
                    && matches!(u.verdict, SemanticVerdict::Changed { body: true, .. })),
                "{label}/{mode:?}: caller must be reported Changed: {units:#?}"
            );
            assert_no_empty_hunks(&forward);

            let reverse = diff_swfs(target, &base, &opts).unwrap();
            assert!(
                reverse.has_differences(),
                "{label}/{mode:?} reverse: {reverse:#?}"
            );
            assert_no_empty_hunks(&reverse);
        }
    }

    // Control: synchronized disp_id renumbering (5 -> 6 on both alpha and caller) folds silently.
    let sync_report = diff_swfs(&base, &synced, &scripts()).unwrap();
    assert!(
        !sync_report.has_differences(),
        "synchronized disp_id renumber must stay quiet: {sync_report:#?}"
    );
}

// -- S02: arithmetic *_i vs non-_i ops and signed-zero constants ----------------------------

#[test]
fn semantic_arithmetic_int_ops_and_signed_zero_are_reported_in_auto_and_as() {
    let binary_pair = |op_a: u8, op_b: u8| {
        let a = abc_swf(
            0,
            "main",
            &single_class_abc("Example", 2, &[0xd1, 0xd2, op_a, 0x48], 0, 2, vec![], |_| {}),
        );
        let b = abc_swf(
            0,
            "main",
            &single_class_abc("Example", 2, &[0xd1, 0xd2, op_b, 0x48], 0, 2, vec![], |_| {}),
        );
        (a, b)
    };
    let unary_pair = |op_a: u8, op_b: u8| {
        let a = abc_swf(
            0,
            "main",
            &single_class_abc("Example", 1, &[0xd1, op_a, 0x48], 0, 2, vec![], |_| {}),
        );
        let b = abc_swf(
            0,
            "main",
            &single_class_abc("Example", 1, &[0xd1, op_b, 0x48], 0, 2, vec![], |_| {}),
        );
        (a, b)
    };

    for (label, (old, new)) in [
        ("add_vs_add_i", binary_pair(0xa0, 0xc5)),
        ("sub_vs_sub_i", binary_pair(0xa1, 0xc6)),
        ("mul_vs_mul_i", binary_pair(0xa2, 0xc7)),
        ("inc_vs_inc_i", unary_pair(0x91, 0xc0)),
        ("dec_vs_dec_i", unary_pair(0x93, 0xc1)),
        ("neg_vs_neg_i", unary_pair(0x90, 0xc4)),
    ] {
        for mode in [ScriptMode::Auto, ScriptMode::As] {
            let report = diff_swfs(
                &old,
                &new,
                &DiffOptions {
                    script_mode: mode,
                    ..scripts()
                },
            )
            .unwrap();
            assert_eq!(report.summary.modified, 1, "{label}/{mode:?}: {report:#?}");
            assert_no_empty_hunks(&report);
        }
    }

    // Bit-distinct signed-zero constants: +0.0 (bits 0x0000...) vs -0.0 (bits 0x8000...),
    // plus the float pool counterpart (+0.0f vs -0.0f). Production p-code fingerprints and
    // semantic op tokens intentionally keep the sign bit distinct, so both Auto (as
    // NormalizedPcode) and As must report a semantic change, and raw P-code must print the
    // differing signed spellings.
    let double_zero_movie = |negative: bool| {
        let abc = single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            let idx = pool::double_id(abc, if negative { -0.0_f64 } else { 0.0_f64 });
            assert_eq!(
                abc.constants.doubles[idx].to_bits(),
                if negative { (-0.0_f64).to_bits() } else { 0.0_f64.to_bits() },
                "fixture must be bit-distinct +0.0 vs -0.0"
            );
            abc.bodies[3].code = vec![0x2f, idx as u8, 0x48];
        });
        abc_swf(0, "main", &abc)
    };
    let old_double = double_zero_movie(false);
    let new_double = double_zero_movie(true);
    assert_ne!(
        old_double.timeline.tags[0].body, new_double.timeline.tags[0].body,
        "signed-zero fixture bytes must differ"
    );
    for mode in [ScriptMode::Auto, ScriptMode::As] {
        let report = diff_swfs(
            &old_double,
            &new_double,
            &DiffOptions {
                script_mode: mode,
                ..scripts()
            },
        )
        .unwrap();
        assert_eq!(
            report.summary.modified, 1,
            "double signed-zero/{mode:?}: {report:#?}"
        );
        assert_no_empty_hunks(&report);
    }
    let auto_zero = diff_swfs(&old_double, &new_double, &scripts()).unwrap();
    let ScriptChange::Modified { units, .. } = &auto_zero.scripts[0].change else {
        panic!("{auto_zero:#?}");
    };
    assert_eq!(units[0].views[0].kind, CodeViewKind::NormalizedPcode, "{units:#?}");
    let auto_zero_text = hunk_text(&auto_zero);
    assert!(
        auto_zero_text.lines().any(|l| l == "- pushdouble 0")
            && auto_zero_text.lines().any(|l| l == "+ pushdouble -0.0"),
        "normalized p-code must distinguish +0.0 from -0.0: {auto_zero_text}"
    );
    let raw_zero = diff_swfs(
        &old_double,
        &new_double,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    let raw_zero_text = hunk_text(&raw_zero);
    assert!(
        raw_zero_text.lines().any(|l| l.starts_with('-') && l.ends_with(" pushdouble 0"))
            && raw_zero_text
                .lines()
                .any(|l| l.starts_with('+') && l.ends_with(" pushdouble -0.0")),
        "raw p-code must distinguish +0.0 from -0.0: {raw_zero_text}"
    );

    let float_zero_movie = |negative: bool| {
        let abc = single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            abc.major = 47;
            abc.minor = 16;
            let idx = pool::float_id(abc, if negative { -0.0_f32 } else { 0.0_f32 });
            assert_eq!(
                abc.constants.floats[idx].to_bits(),
                if negative { (-0.0_f32).to_bits() } else { 0.0_f32.to_bits() },
                "fixture must be bit-distinct +0.0f vs -0.0f"
            );
            abc.bodies[3].code = vec![0x22, idx as u8, 0x48];
        });
        abc_swf(0, "main", &abc)
    };
    let old_float = float_zero_movie(false);
    let new_float = float_zero_movie(true);
    assert_ne!(
        old_float.timeline.tags[0].body, new_float.timeline.tags[0].body,
        "float signed-zero fixture bytes must differ"
    );
    for mode in [ScriptMode::Auto, ScriptMode::As] {
        let report = diff_swfs(
            &old_float,
            &new_float,
            &DiffOptions {
                script_mode: mode,
                ..scripts()
            },
        )
        .unwrap();
        assert_eq!(
            report.summary.modified, 1,
            "float signed-zero/{mode:?}: {report:#?}"
        );
        assert_no_empty_hunks(&report);
    }
    let raw_float = diff_swfs(
        &old_float,
        &new_float,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    let raw_float_text = hunk_text(&raw_float);
    assert!(
        raw_float_text.lines().any(|l| l.starts_with('-') && l.ends_with(" pushfloat 0f"))
            && raw_float_text
                .lines()
                .any(|l| l.starts_with('+') && l.ends_with(" pushfloat -0.0f")),
        "raw p-code must distinguish +0.0f from -0.0f: {raw_float_text}"
    );
}

// -- S03: As mode failed AST (one-sided, both-sided) and scope-depth-only change ------------

#[test]
fn as_mode_handles_failed_asts_and_scope_depth_only_changes_without_empty_hunks() {
    let as_opts = DiffOptions {
        script_mode: ScriptMode::As,
        ..scripts()
    };

    // 1) One-sided failed AST: healthy body vs damaged mid-instruction jump.
    let healthy = abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[0x24, 7, 0x48], 0, 2, vec![], |_| {}),
    );
    let legal_control = mid_instruction_jump_abc(4);
    let broken_a = mid_instruction_jump_abc_deliberately_invalid(5);
    let broken_b = mid_instruction_jump_abc_deliberately_invalid(7);
    assert!(
        !run_disasm_fails(&legal_control),
        "legal boundary target side must remain a positive control"
    );
    assert_eq!(
        run_body_state(&legal_control),
        lumen::abc::decomp::inspection::BodyState::Ok,
        "legal boundary target side must produce a complete AST"
    );
    for (label, broken) in [("broken_a", &broken_a), ("broken_b", &broken_b)] {
        assert!(run_disasm_fails(broken), "{label} must fail disassembly");
        let state = run_body_state(broken);
        assert!(
            matches!(
                state,
                lumen::abc::decomp::inspection::BodyState::CfgFallbackEmpty
                    | lumen::abc::decomp::inspection::BodyState::DecoderRecovered
                    | lumen::abc::decomp::inspection::BodyState::Failed { .. }
            ),
            "{label} AST must be failed/degraded, got {state:?}"
        );
    }

    let one_sided = diff_swfs(&healthy, &broken_a, &as_opts).unwrap();
    assert_eq!(one_sided.summary.modified, 1, "{one_sided:#?}");
    assert_no_empty_hunks(&one_sided);
    let one_sided_text = hunk_text(&one_sided);
    assert!(
        one_sided_text.contains("// ActionScript unavailable"),
        "one-sided failed AST must render unavailability placeholder, not an empty body: {one_sided_text}"
    );

    // 2) Both-sided failed AST with differing bytecode: still non-empty explanatory hunk.
    let both_failed = diff_swfs(&broken_a, &broken_b, &as_opts).unwrap();
    assert_eq!(both_failed.summary.modified, 1, "{both_failed:#?}");
    assert_no_empty_hunks(&both_failed);
    let both_text = hunk_text(&both_failed);
    assert!(
        both_text.contains("// ActionScript unavailable"),
        "both-sided failed AST in As mode must explain unavailability: {both_text}"
    );

    // 3) Same ActionScript, only max_scope_depth changes (2 -> 5): layout noise folds in As,
    //    while retaining it under show_non_semantic still yields an explanatory non-empty hunk.
    let scope_a = abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[0x24, 7, 0x48], 0, 2, vec![], |_| {}),
    );
    let scope_b = abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[0x24, 7, 0x48], 0, 5, vec![], |_| {}),
    );
    let scope_as = diff_swfs(&scope_a, &scope_b, &as_opts).unwrap();
    assert!(scope_as.scripts.is_empty(), "{scope_as:#?}");
    assert_eq!(scope_as.summary.modified, 0, "{scope_as:#?}");
    assert_eq!(scope_as.summary.non_semantic_suppressed, 1, "{scope_as:#?}");
    let scope_shown = diff_swfs(
        &scope_a,
        &scope_b,
        &DiffOptions {
            show_non_semantic: true,
            ..as_opts.clone()
        },
    )
    .unwrap();
    assert_eq!(scope_shown.scripts.len(), 1, "{scope_shown:#?}");
    let ScriptChange::Modified { structure, units } = &scope_shown.scripts[0].change else {
        panic!("expected Modified script: {scope_shown:#?}");
    };
    assert!(structure.is_empty(), "{structure:#?}");
    assert_eq!(units.len(), 1, "{units:#?}");
    assert_eq!(units[0].verdict, SemanticVerdict::NonSemantic, "{units:#?}");
    assert_eq!(units[0].views.len(), 1, "{units:#?}");
    assert_eq!(units[0].views[0].kind, CodeViewKind::As, "{units:#?}");
    assert!(
        units[0].views[0]
            .hunks
            .iter()
            .any(|hunk| !hunk.lines.is_empty()),
        "{units:#?}"
    );
    assert_no_empty_hunks(&scope_shown);
    let scope_text = hunk_text(&scope_shown);
    assert!(
        scope_text.contains("ActionScript identical"),
        "scope-depth-only change retained under show_non_semantic must emit an explanatory hunk: {scope_text}"
    );
}

// -- S04: AS2 DoAction trailing bytes after End in strict Pcode and show_non_semantic -------

#[test]
fn avm1_trailing_bytes_after_end_stay_consistent_in_pcode_and_expanded_modes() {
    // Push "ok" (0x96, len=4, type=0, "ok\0"), Trace (0x26), End (0x00), + trailing garbage.
    let movie = |trailing: &[u8]| {
        let mut bytes = vec![0x96, 4, 0, 0, b'o', b'k', 0, 0x26, 0x00];
        bytes.extend_from_slice(trailing);
        swf(vec![Tag::new(code::DO_ACTION, bytes)])
    };
    let old = movie(&[0xde, 0xad]);
    let new = movie(&[0xbe, 0xef]);

    // Strict Pcode mode: trailing bytes after End must be reported with non-empty hunks.
    let pcode_opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let strict = diff_swfs(&old, &new, &pcode_opts).unwrap();
    assert_eq!(strict.summary.modified, 1, "{strict:#?}");
    assert_no_empty_hunks(&strict);
    let strict_text = hunk_text(&strict);
    assert!(
        strict_text.contains("trailing bytes after End")
            && strict_text.contains("de ad")
            && strict_text.contains("be ef"),
        "strict Pcode must expose differing trailing bytes: {strict_text}"
    );

    // Default Auto mode folds dead trailing bytes as non-semantic.
    let auto = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(!auto.has_differences(), "{auto:#?}");
    assert_eq!(auto.summary.non_semantic_suppressed, 1, "{auto:#?}");

    // Expanded (`show_non_semantic`) keeps it visible as NonSemantic with non-empty raw hunks.
    let expanded = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            show_non_semantic: true,
            ..scripts()
        },
    )
    .unwrap();
    assert_eq!(expanded.summary.modified, 1, "{expanded:#?}");
    assert_no_empty_hunks(&expanded);
    let expanded_text = hunk_text(&expanded);
    assert!(
        expanded_text.contains("de ad") && expanded_text.contains("be ef"),
        "expanded view must show trailing bytes rather than an empty hunk: {expanded_text}"
    );
}

// -- A01: dynamic x++ vs x += 1 and multi-segment getter chains stay semantic ---------------

#[test]
fn standalone_update_does_not_fold_dynamic_add_or_multi_segment_getters() {
    // 1) Dynamic parameter `x`: `x++` (`increment`) vs `x += 1` (`pushbyte 1; add`) differ when
    //    `x` holds `"10"` (11 vs `"101"`).
    let dynamic_inc = abc_swf(
        0,
        "main",
        &single_class_abc(
            "Example",
            1,
            &[0xd1, 0x91, 0xd5, 0x47], // getlocal1; increment; setlocal1; returnvoid
            0,
            2,
            vec![],
            |_| {},
        ),
    );
    let dynamic_add = abc_swf(
        0,
        "main",
        &single_class_abc(
            "Example",
            1,
            &[0xd1, 0x24, 0x01, 0xa0, 0xd5, 0x47], // getlocal1; pushbyte 1; add; setlocal1; returnvoid
            0,
            2,
            vec![],
            |_| {},
        ),
    );
    let report = diff_swfs(&dynamic_inc, &dynamic_add, &scripts()).unwrap();
    assert_eq!(
        report.summary.modified, 1,
        "dynamic x++ vs x += 1 must not fold: {report:#?}"
    );
    assert_no_empty_hunks(&report);

    // 2) Multi-segment property chain `param1.b.c`: `param1.b.c = param1.b.c - 1` evaluates
    //    `param1.b` twice vs `--param1.b.c` once (observable if `b` is a getter).
    let make_chain = |twice: bool| {
        let abc = single_class_abc("Example", 1, &[], 0, 2, vec![], |abc| {
            let pkg = pool::ns(abc, ns_kind::PACKAGE, "");
            let b_qn = pool::qname(abc, pkg, "b");
            let c_qn = pool::qname(abc, pkg, "c");
            abc.bodies[3].code = if twice {
                // getlocal1; getproperty b; getlocal1; getproperty b; getproperty c;
                // pushbyte 1; subtract; setproperty c; returnvoid
                vec![
                    0xd1, 0x66, b_qn as u8, 0xd1, 0x66, b_qn as u8, 0x66, c_qn as u8, 0x24, 0x01,
                    0xa1, 0x61, c_qn as u8, 0x47,
                ]
            } else {
                // getlocal1; getproperty b; dup; getproperty c; decrement; setproperty c; returnvoid
                vec![
                    0xd1, 0x66, b_qn as u8, 0x2a, 0x66, c_qn as u8, 0x93, 0x61, c_qn as u8, 0x47,
                ]
            };
        });
        abc_swf(0, "main", &abc)
    };
    let once_swf = make_chain(false);
    let twice_swf = make_chain(true);
    let chain_report = diff_swfs(&once_swf, &twice_swf, &scripts()).unwrap();
    assert_eq!(
        chain_report.summary.modified, 1,
        "multi-segment chain getter evaluation count change must not fold: {chain_report:#?}"
    );
    assert_no_empty_hunks(&chain_report);
}

// -- A02: swapped side-effecting static initializer calls preserve execution order ----------

#[test]
fn swapped_side_effecting_static_initializers_preserve_execution_order() {
    let make = |a_first: bool| -> Swf {
        let mut abc = Abc::empty();
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let cls = pool::qname(&mut abc, pkg, "InitOrder");
        let field_a = pool::qname(&mut abc, pkg, "a");
        let field_b = pool::qname(&mut abc, pkg, "b");
        let fn_f = pool::qname(&mut abc, pkg, "f");
        let fn_g = pool::qname(&mut abc, pkg, "g");
        let script_init = method(&mut abc, &[0x47]);
        let mut cinit_code = vec![0xd0, 0x30]; // getlocal0; pushscope
        let mut assign = |field: usize, callee: usize| {
            // findproperty <field>; findpropstrict <callee>; callproperty <callee>, 0; initproperty <field>
            cinit_code.extend([
                0x5e,
                field as u8,
                0x5d,
                callee as u8,
                0x46,
                callee as u8,
                0x00,
                0x68,
                field as u8,
            ]);
        };
        if a_first {
            assign(field_a, fn_f);
            assign(field_b, fn_g);
        } else {
            assign(field_b, fn_g);
            assign(field_a, fn_f);
        }
        cinit_code.push(0x47); // returnvoid
        let cinit = method(&mut abc, &cinit_code);
        let iinit = method(&mut abc, &[0x47]);
        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![
                Trait {
                    name: field_a,
                    attrs: 0,
                    data: TraitData::Slot {
                        slot_id: 1,
                        type_name: 0,
                        value: None,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: field_b,
                    attrs: 0,
                    data: TraitData::Slot {
                        slot_id: 2,
                        type_name: 0,
                        value: None,
                    },
                    metadata: vec![],
                },
            ],
        });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class {
                    slot_id: 0,
                    class: 0,
                },
                metadata: vec![],
            }],
        });
        abc_swf(0, "main", &abc)
    };

    let old = make(true);
    let new = make(false);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        report.summary.modified, 1,
        "swapping two side-effecting static initializers must be reported: {report:#?}"
    );
    assert_no_empty_hunks(&report);
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("{report:#?}");
    };
    assert!(
        units.iter().any(|u| matches!(u.verdict, SemanticVerdict::Changed { body: true, .. })),
        "class initializer body must be reported Changed: {units:#?}"
    );
}

// -- A03: swapping two distinct Embed-form identifiers stays a semantic difference ----------

#[test]
fn swapped_distinct_embed_identifiers_remain_a_semantic_difference() {
    let make = |first: &str, second: &str| {
        let abc = single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            let pkg = pool::ns(abc, ns_kind::PACKAGE, "");
            let a = pool::qname(abc, pkg, first);
            let b = pool::qname(abc, pkg, second);
            // getlex <first>; getlex <second>; newarray 2; returnvalue
            abc.bodies[3].code = vec![0x60, a as u8, 0x60, b as u8, 0x56, 0x02, 0x48];
        });
        abc_swf(0, "main", &abc)
    };
    // Valid Flex embed forms (`Name$hex-digits`), sharing one stem and differing only in the
    // pure numeric trailing id: both enter the Embed normalization path, whose stem collapse
    // must not turn the swap of two distinct raw identifiers into equality.
    let embed_a = "AssetA$0123456789abcdef-1";
    let embed_b = "AssetA$0123456789abcdef-2";
    let old = make(embed_a, embed_b);
    let swapped = make(embed_b, embed_a);
    assert_ne!(
        old.timeline.tags[0].body, swapped.timeline.tags[0].body,
        "swapping the embeds must change the fixture bytes"
    );
    let same = diff_swfs(&old, &old, &scripts()).unwrap();
    assert!(!same.has_differences(), "identical embeds must stay equal: {same:#?}");

    let report = diff_swfs(&old, &swapped, &scripts()).unwrap();
    assert_eq!(
        report.summary.modified, 1,
        "swapping two distinct Embed identifiers must not normalize equal: {report:#?}"
    );
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("{report:#?}");
    };
    assert!(
        units.iter().any(|u| matches!(
            u.verdict,
            SemanticVerdict::Changed { body: true, .. }
        )),
        "the swapped body must be semantically changed: {units:#?}"
    );
    assert_no_empty_hunks(&report);
    let text = hunk_text(&report);
    assert!(
        text.contains("AssetA"),
        "Embed stem must stay visible in the source diff: {text}"
    );

    // Raw p-code keeps the full raw identifiers, including their numeric trailing ids.
    let raw = diff_swfs(
        &old,
        &swapped,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        },
    )
    .unwrap();
    assert_eq!(raw.summary.modified, 1, "{raw:#?}");
    let raw_text = hunk_text(&raw);
    assert!(
        raw_text.contains(embed_a) && raw_text.contains(embed_b),
        "both raw Embed identities must remain visible in raw p-code: {raw_text}"
    );
}

// -- A04: real user `local0` does not collide with generated register `local0` across sides -

#[test]
fn real_local0_identifier_does_not_collide_with_generated_register_across_sides() {
    // Old reads the real lexical/global `local0`; new reads unnamed local register 2 (which
    // prints as `local0` after normalization). Cross-side comparison must distinguish them.
    let old = abc_swf(
        0,
        "main",
        &single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            let pkg = pool::ns(abc, ns_kind::PACKAGE, "");
            let lex_local0 = pool::qname(abc, pkg, "local0");
            // getlex local0; returnvalue
            abc.bodies[3].code = vec![0x60, lex_local0 as u8, 0x48];
        }),
    );
    let new = abc_swf(
        0,
        "main",
        &single_class_abc(
            "Example",
            0,
            &[0xd2, 0x48], // getlocal2; returnvalue
            0,
            2,
            vec![],
            |_| {},
        ),
    );
    for mode in [ScriptMode::Auto, ScriptMode::As] {
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                script_mode: mode,
                ..scripts()
            },
        )
        .unwrap();
        assert_eq!(
            report.summary.modified, 1,
            "{mode:?}: real `local0` must not match generated register `local0`: {report:#?}"
        );
        assert_no_empty_hunks(&report);
    }
}

// -- A05: implicit-receiver fold respects NEED_REST, NEED_ARGUMENTS, and AS2 catch(e) -------

#[test]
fn implicit_receiver_fold_respects_rest_arguments_and_as2_untyped_catch() {
    use lumen::abc::method_flags;

    let make_as3 = |flags: u8, field: &str, use_this: bool| {
        let abc = single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
            abc.methods[3].flags = flags;
            let pkg = pool::ns(abc, ns_kind::PACKAGE, "");
            let name = pool::qname(abc, pkg, field);
            abc.bodies[3].code = if use_this {
                // getlocal0; getproperty <field>; returnvalue
                vec![0xd0, 0x66, name as u8, 0x48]
            } else {
                // getlocal1 (arguments or rest register when 0 params); returnvalue
                vec![0xd1, 0x48]
            };
        });
        abc_swf(0, "main", &abc)
    };

    // NEED_ARGUMENTS: `return this.arguments;` vs `return arguments;` must NOT fold.
    let args_this = make_as3(method_flags::NEED_ARGUMENTS, "arguments", true);
    let args_local = make_as3(method_flags::NEED_ARGUMENTS, "arguments", false);
    let args_report = diff_swfs(&args_this, &args_local, &scripts()).unwrap();
    assert_eq!(
        args_report.summary.modified, 1,
        "this.arguments vs arguments under NEED_ARGUMENTS must not fold: {args_report:#?}"
    );
    assert_no_empty_hunks(&args_report);

    // NEED_REST: `return this.rest;` vs `return rest;` must NOT fold.
    let rest_this = make_as3(method_flags::NEED_REST, "rest", true);
    let rest_local = make_as3(method_flags::NEED_REST, "rest", false);
    let rest_report = diff_swfs(&rest_this, &rest_local, &scripts()).unwrap();
    assert_eq!(
        rest_report.summary.modified, 1,
        "this.rest vs rest under NEED_REST must not fold: {rest_report:#?}"
    );
    assert_no_empty_hunks(&rest_report);

    // AS2 untyped `catch (e)`: `trace(this.e)` vs `trace(e)` inside catch must NOT fold.
    let as2_movie = |source: &str| {
        use lumen::action::compile::{compile, Target};
        let bytes = compile(source, 10, Target::Actions, &[], None)
            .unwrap()
            .actions
            .to_bytes();
        swf(vec![Tag::new(code::DO_ACTION, bytes)])
    };
    let catch_this = as2_movie("try { f(); } catch (e) { trace(this.e); }");
    let catch_local = as2_movie("try { f(); } catch (e) { trace(e); }");
    let catch_report = diff_swfs(&catch_this, &catch_local, &scripts()).unwrap();
    assert_eq!(
        catch_report.summary.modified, 1,
        "this.e vs e inside AS2 untyped catch(e) must not fold: {catch_report:#?}"
    );
    assert_no_empty_hunks(&catch_report);
}

// -- C01: verdict-only (`include_hunks: false`) added & removed degraded scripts match full -

#[test]
fn verdict_only_added_and_removed_degraded_scripts_match_full_fallback_and_warnings() {
    let empty = swf(vec![]);
    let degraded = mid_instruction_jump_abc_deliberately_invalid(5);

    for (label, old, new) in [
        ("added_degraded", &empty, &degraded),
        ("removed_degraded", &degraded, &empty),
    ] {
        let full = diff_swfs(old, new, &scripts()).unwrap();
        let lean = diff_swfs(
            old,
            new,
            &DiffOptions {
                include_hunks: false,
                ..scripts()
            },
        )
        .unwrap();

        assert!(
            full.summary.fallback_to_pcode >= 1,
            "{label}: fixture must trigger p-code fallback: {full:#?}"
        );
        assert_eq!(
            lean.summary, full.summary,
            "{label}: stat/verdict-only summary must match full run"
        );
        assert_eq!(
            lean.warnings, full.warnings,
            "{label}: stat/verdict-only warnings must match full run"
        );
        assert_eq!(lean.scripts.len(), full.scripts.len(), "{label}");
        match &lean.scripts[0].change {
            ScriptChange::Added { hunks } | ScriptChange::Removed { hunks } => {
                assert!(hunks.is_empty(), "{label}: lean run must drop hunks");
            }
            other => panic!("{label}: unexpected script change {other:#?}"),
        }
        assert_no_empty_hunks(&full);
    }
}

#[test]
fn file_private_same_stem_swapped_declaration_identity_is_reported() {
    // Two private namespaces share one file stem (`File.as$1`, `File.as$2`) but are distinct
    // bindings. Swapping which binding receives each initializer value must not disappear.
    let make = |masked_swap: bool| {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let (file1, file2) = if masked_swap {
            let file2 = pool::ns(&mut abc, ns_kind::PRIVATE, "File.as$2");
            let file1 = pool::ns(&mut abc, ns_kind::PRIVATE, "File.as$1");
            (file1, file2)
        } else {
            let file1 = pool::ns(&mut abc, ns_kind::PRIVATE, "File.as$1");
            let file2 = pool::ns(&mut abc, ns_kind::PRIVATE, "File.as$2");
            (file1, file2)
        };
        let slot1 = pool::qname(&mut abc, file1, "x");
        let slot2 = pool::qname(&mut abc, file2, "x");
        let (first, second) = if masked_swap { (slot2, slot1) } else { (slot1, slot2) };
        let iinit = method(
            &mut abc,
            &[
                0xd0, 0x30, 0xd0, 0x24, 1, 0x61, first as u8,
                0xd0, 0x24, 2, 0x61, second as u8, 0x47,
            ],
        );
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "pkg");
        let cls = pool::qname(&mut abc, pkg, "Host");
        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![
                Trait {
                    name: slot1,
                    attrs: 0,
                    data: TraitData::Slot { slot_id: 1, type_name: 0, value: None },
                    metadata: vec![],
                },
                Trait {
                    name: slot2,
                    attrs: 0,
                    data: TraitData::Slot { slot_id: 2, type_name: 0, value: None },
                    metadata: vec![],
                },
            ],
        });
        abc.classes.push(Class { cinit, traits: vec![] });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class { slot_id: 0, class: 0 },
                metadata: vec![],
            }],
        });
        abc_swf(0, "main", &abc)
    };
    let old = make(false);
    let new = make(true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(report.has_differences(), "{report:#?}");
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("expected Modified script: {report:#?}");
    };
    assert!(
        units.iter().any(|u| matches!(u.verdict, SemanticVerdict::Changed { body: true, .. })),
        "swapped private namespace identity must change the initializer body: {units:#?}"
    );
    assert_no_empty_hunks(&report);
}

#[test]
fn file_private_same_stem_numbering_drift_stays_quiet() {
    let make = |stamp: &str, shift_index: bool| {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        if shift_index {
            pool::ns(&mut abc, ns_kind::PRIVATE, "Other.as$99");
        }
        let file = pool::ns(&mut abc, ns_kind::PRIVATE, &format!("File.as${stamp}"));
        let slot = pool::qname(&mut abc, file, "x");
        let iinit = method(
            &mut abc,
            &[0xd0, 0x30, 0xd0, 0x24, 7, 0x61, slot as u8, 0x47],
        );
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "pkg");
        let cls = pool::qname(&mut abc, pkg, "Host");
        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![Trait {
                name: slot,
                attrs: 0,
                data: TraitData::Slot { slot_id: 1, type_name: 0, value: None },
                metadata: vec![],
            }],
        });
        abc.classes.push(Class { cinit, traits: vec![] });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class { slot_id: 0, class: 0 },
                metadata: vec![],
            }],
        });
        abc_swf(0, "main", &abc)
    };
    let old = make("1", false);
    let new = make("2", false);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(!report.has_differences(), "{report:#?}");

    // The same stamp drift where an unrelated namespace also shifts the file namespace's
    // raw pool index: the temporary `#<ns>` suffix moves, but the semantic identity does not.
    let shifted = make("2", true);
    let report = diff_swfs(&old, &shifted, &scripts()).unwrap();
    assert!(!report.has_differences(), "{report:#?}");
}


#[test]
fn anonymous_private_namespace_usage_swap_is_reported_in_all_modes() {
    let make = |swapped: bool| {
        abc_swf(
            0,
            "main",
            &single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
                let priv_a = pool::namespace_id_of(abc, ns_kind::PRIVATE, 0, 0, true) as usize;
                let priv_b = pool::namespace_id_of(abc, ns_kind::PRIVATE, 0, 1, true) as usize;
                let x_a = pool::qname(abc, priv_a, "x");
                let x_b = pool::qname(abc, priv_b, "x");
                let order = if swapped { [x_b, x_a] } else { [x_a, x_b] };
                let mut code = Vec::with_capacity(11);
                for mn in order {
                    code.push(0x60); // getlex <QName(PrivateNamespace(null), "x")>
                    code.extend(u30(mn));
                    code.push(0x29); // pop
                }
                code.push(0x47); // returnvoid
                abc.bodies[3].code = code;
            }),
        )
    };
    let old = make(false);
    let new = make(true);
    for mode in [ScriptMode::Auto, ScriptMode::As, ScriptMode::Pcode] {
        let opts = DiffOptions {
            script_mode: mode,
            ..scripts()
        };
        for (label, a, b) in [("forward", &old, &new), ("reverse", &new, &old)] {
            let report = diff_swfs(a, b, &opts).unwrap();
            assert!(
                report.has_differences(),
                "{mode:?}/{label}: swapping two anonymous private namespaces must differ: {report:#?}"
            );
            assert_eq!(report.summary.modified, 1, "{mode:?}/{label}: {report:#?}");
            assert_eq!(
                report.summary.non_semantic_suppressed, 0,
                "{mode:?}/{label}: {report:#?}"
            );
            let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
                panic!("{mode:?}/{label}: {report:#?}");
            };
            assert!(structure.is_empty(), "{mode:?}/{label}: {structure:#?}");
            assert_eq!(units.len(), 1, "{mode:?}/{label}: {units:#?}");
            assert_eq!(units[0].name, "static run", "{mode:?}/{label}: {units:#?}");
            assert_eq!(
                units[0].verdict,
                SemanticVerdict::Changed {
                    signature: false,
                    metadata: false,
                    body: true
                },
                "{mode:?}/{label}: {units:#?}"
            );
            assert!(!units[0].views.is_empty(), "{mode:?}/{label}: {units:#?}");
            assert_no_empty_hunks(&report);
        }
    }
}

#[test]
fn callstatic_only_untrafted_method_body_edit_is_reported() {
    let make = |value: u8| {
        abc_swf(
            0,
            "main",
            &single_class_abc("Example", 0, &[], 0, 2, vec![], |abc| {
                let helper = method(abc, &[0x24, value, 0x48]);
                abc.methods[helper].name = pool::str_id(abc, "helper");
                // Script initializer: getlocal0; pushscope; callstatic helper 0; pop; returnvoid
                abc.bodies[0].code = vec![0xd0, 0x30, 0x44, helper as u8, 0x00, 0x29, 0x47];
            }),
        )
    };
    let old = make(1);
    let new = make(2);
    for mode in [ScriptMode::Auto, ScriptMode::As, ScriptMode::Pcode] {
        for (label, a, b) in [("forward", &old, &new), ("reverse", &new, &old)] {
            let report = diff_swfs(
                a,
                b,
                &DiffOptions {
                    script_mode: mode,
                    ..scripts()
                },
            )
            .unwrap();
            assert!(
                report.has_differences(),
                "{mode:?}/{label}: unowned callstatic callee change must be reported: {report:#?}"
            );
        }
    }
}

// -- Method namespace moves: `public` <-> `protected` same local name qualifies both sides -----

#[test]
fn method_namespace_move_qualifies_removed_and_added_units_in_all_modes_and_verdict_only() {
    let make = |kind: u8, ns: &str| {
        abc_swf(
            0,
            "main",
            &single_class_abc("Example", 0, &[0x24, 0x07, 0x48], 0, 2, vec![], |abc| {
                let ns = pool::ns(abc, kind, ns);
                abc.classes[0].traits[0].name = pool::qname(abc, ns, "run");
            }),
        )
    };
    let public = make(ns_kind::PACKAGE, "");
    let protected = make(ns_kind::PROTECTED, "demo:Example");
    let package = make(ns_kind::PACKAGE, "demo");
    let custom = make(ns_kind::NAMESPACE, "demo");
    let explicit = make(ns_kind::EXPLICIT, "demo");
    let public_name = "static run";
    let protected_name = "static ProtectedNamespace(\"demo:Example\")::run";

    let changed_names = |report: &DiffReport| -> (String, String) {
        assert_eq!(report.summary.modified, 1, "{report:#?}");
        assert_eq!(
            (report.summary.added, report.summary.removed),
            (0, 0),
            "{report:#?}"
        );
        let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
            panic!("expected Modified demo.Example: {report:#?}");
        };
        assert!(structure.is_empty(), "{structure:#?}");
        assert_eq!(units.len(), 2, "{units:#?}");
        assert!(
            units.windows(2).all(|pair| pair[0].name <= pair[1].name),
            "qualified unit names must be sorted: {units:#?}"
        );
        let mut removed = units
            .iter()
            .filter(|unit| unit.verdict == SemanticVerdict::Removed);
        let removed_name = removed
            .next()
            .unwrap_or_else(|| panic!("missing Removed unit: {report:#?}"))
            .name
            .clone();
        assert!(removed.next().is_none(), "{report:#?}");
        let mut added = units
            .iter()
            .filter(|unit| unit.verdict == SemanticVerdict::Added);
        let added_name = added
            .next()
            .unwrap_or_else(|| panic!("missing Added unit: {report:#?}"))
            .name
            .clone();
        assert!(added.next().is_none(), "{report:#?}");
        (removed_name, added_name)
    };

    for mode in [ScriptMode::Auto, ScriptMode::As, ScriptMode::Pcode] {
        for (direction, old, new, removed, added) in [
            ("package/custom", &package, &custom, "static demo::run", r#"static Namespace("demo")::run"#),
            ("custom/package", &custom, &package, r#"static Namespace("demo")::run"#, "static demo::run"),
            ("custom/explicit", &custom, &explicit, r#"static Namespace("demo")::run"#, r#"static ExplicitNamespace("demo")::run"#),
            ("explicit/custom", &explicit, &custom, r#"static ExplicitNamespace("demo")::run"#, r#"static Namespace("demo")::run"#),
            ("forward", &public, &protected, public_name, protected_name),
            ("reverse", &protected, &public, protected_name, public_name),
        ] {
            let opts = DiffOptions {
                script_mode: mode,
                ..scripts()
            };
            let report = diff_swfs(old, new, &opts).unwrap();
            assert_no_empty_hunks(&report);
            assert_eq!(
                changed_names(&report),
                (removed.to_owned(), added.to_owned()),
                "{mode:?}/{direction}: {report:#?}"
            );
            for unit in match &report.scripts[0].change {
                ScriptChange::Modified { units, .. } => units,
                other => panic!("expected Modified: {other:#?}"),
            } {
                assert!(!unit.views.is_empty(), "{mode:?}/{direction}: {unit:#?}");
            }

            let lean = diff_swfs(
                old,
                new,
                &DiffOptions {
                    include_hunks: false,
                    ..opts.clone()
                },
            )
            .unwrap();
            assert_eq!(
                lean.summary, report.summary,
                "{mode:?}/{direction}: verdict-only summary must match full run: {lean:#?}"
            );
            assert_eq!(
                lean.warnings, report.warnings,
                "{mode:?}/{direction}: verdict-only warnings must match full run"
            );
            assert_eq!(
                changed_names(&lean),
                changed_names(&report),
                "{mode:?}/{direction}: verdict-only names must match full run"
            );
            for unit in match &lean.scripts[0].change {
                ScriptChange::Modified { units, .. } => units,
                other => panic!("expected Modified: {other:#?}"),
            } {
                assert!(unit.views.is_empty(), "{mode:?}/{direction}: {unit:#?}");
            }
        }
    }
}

fn assert_body_change_in_all_modes(old: &Swf, new: &Swf, name: &str) {
    for script_mode in [ScriptMode::Auto, ScriptMode::As, ScriptMode::Pcode] {
        for (a, b) in [(old, new), (new, old)] {
            let opts = DiffOptions {
                script_mode,
                ..scripts()
            };
            let report = diff_swfs(a, b, &opts).unwrap();
            assert!(report.is_complete(), "{report:#?}");
            assert_eq!(report.summary.modified, 1, "{script_mode:?}: {report:#?}");
            let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
                panic!("{report:#?}");
            };
            assert_eq!(units.len(), 1);
            assert_eq!(units[0].name, name);
            assert!(matches!(
                units[0].verdict,
                SemanticVerdict::Changed { body: true, .. }
            ));
            assert!(units[0]
                .views
                .iter()
                .any(|v| v.hunks.iter().any(|h| !h.lines.is_empty())));
            let lean = diff_swfs(
                a,
                b,
                &DiffOptions {
                    include_hunks: false,
                    ..opts
                },
            )
            .unwrap();
            assert_eq!(lean.summary, report.summary);
        }
    }
}

#[test]
fn xml_escape_operations_are_not_interchangeable() {
    // AVM2 p. 59: attribute escaping and element conversion differ for quotes.
    let make = |opcode| {
        let abc = single_class_abc("Example", 1, &[0xd1, opcode, 0x48], 0, 2, vec![], |_| {});
        abc_swf(0, "main", &abc)
    };
    assert_body_change_in_all_modes(&make(0x71), &make(0x72), "static run");
}

#[test]
fn invalid_activation_method_reference_marks_abc_incomplete() {
    let abc = single_class_abc("Example", 0, &[0x47], 0, 2, vec![], |abc| {
        let name = pool::qname_of(abc, "local", ns_kind::PACKAGE, "");
        abc.bodies[3].traits.push(Trait {
            name,
            attrs: 0,
            metadata: vec![],
            data: TraitData::Function {
                slot_id: 1,
                method: abc.methods.len(),
            },
        });
    });
    let malformed = abc_swf_with_defects(
        0,
        "main",
        &abc,
        "invalid activation function",
        &[Defect::PoolIndex],
    );
    let report = diff_swfs(&malformed, &malformed, &scripts()).unwrap();
    assert!(!report.is_complete(), "{report:#?}");
    assert_eq!(report.incomplete.len(), 1);
    assert_eq!(report.incomplete[0].raw_bytes_differ, Some(false));
    assert!(!report.has_differences());
}

#[test]
fn dynamic_this_read_is_not_a_strict_lexical_lookup() {
    let make = |explicit| {
        let abc = single_class_abc("Example", 0, &[0x47], 0, 2, vec![], |abc| {
            let x = pool::qname_of(abc, "x", ns_kind::PACKAGE, "") as u8;
            // Dynamic instance with no declared x. A lexical search can select a global instead.
            abc.instances[0]
                .traits
                .push(abc.classes[0].traits.remove(0));
            abc.bodies[3].code = if explicit {
                vec![0xd0, 0x30, 0xd0, 0x66, x, 0x48]
            } else {
                vec![0xd0, 0x30, 0x5d, x, 0x66, x, 0x48]
            };
        });
        abc_swf(0, "main", &abc)
    };
    assert_body_change_in_all_modes(&make(true), &make(false), "run");
}

#[test]
fn default_xml_namespace_changes_are_reported() {
    let make = |uri: &str| {
        let abc = single_class_abc("Example", 0, &[0x47], 0, 2, vec![], |abc| {
            abc.methods[3].flags |= lumen::abc::method_flags::SET_DXNS;
            abc.bodies[3].code = vec![0x06, pool::str_id(abc, uri) as u8, 0x47];
        });
        abc_swf(0, "main", &abc)
    };
    assert_body_change_in_all_modes(&make("urn:one"), &make("urn:two"), "static run");
}

#[test]
fn declared_receiver_folds_with_duplicate_qname_entries() {
    let make = |explicit, singleton_set| {
        let abc = single_class_abc("Example", 0, &[0x47], 0, 2, vec![], |abc| {
            let x = pool::qname_of(abc, "x", ns_kind::PACKAGE, "");
            abc.instances[0]
                .traits
                .push(abc.classes[0].traits.remove(0));
            abc.instances[0].traits.push(Trait {
                name: x,
                attrs: 0,
                metadata: vec![],
                data: TraitData::Slot {
                    slot_id: 1,
                    type_name: 0,
                    value: None,
                },
            });
            let alias = abc.constants.multinames.len() as u8;
            let mn = if singleton_set {
                let ns = pool::ns(abc, ns_kind::PACKAGE, "");
                lumen::abc::Multiname::Multiname {
                    attr: false,
                    name: pool::str_id(abc, "x"),
                    ns_set: pool::ns_set_id(abc, &[ns], true) as usize,
                }
            } else {
                abc.constants.multinames[x].clone()
            };
            abc.constants.multinames.push(mn);
            abc.bodies[3].code = if explicit {
                vec![0xd0, 0x30, 0xd0, 0x66, x as u8, 0x48]
            } else {
                vec![0xd0, 0x30, 0x5d, alias, 0x66, alias, 0x48]
            };
        });
        abc_swf(0, "main", &abc)
    };
    for singleton_set in [false, true] {
        let (a, b) = (make(true, singleton_set), make(false, singleton_set));
        for (old, new) in [(&a, &b), (&b, &a)] {
            let report = diff_swfs(old, new, &scripts()).unwrap();
            assert!(!report.has_differences(), "singleton_set={singleton_set}: {report:#?}");
        }
    }
}

#[test]
fn high_scope_indices_survive_semantic_comparison_and_deobfuscation() {
    let make = |index| {
        let mut code = [0xd0, 0x30].repeat(129);
        code.extend([0xd1, 0x30, 0x65, index, 0x48]);
        abc_swf(
            0,
            "main",
            &single_class_abc("Example", 1, &code, 0, 130, vec![], |_| {}),
        )
    };
    let (a, b) = (make(128), make(129));
    for deobfuscate in [false, true] {
        for script_mode in [ScriptMode::Auto, ScriptMode::As, ScriptMode::Pcode] {
            let opts = DiffOptions {
                script_mode,
                deobfuscate,
                ..scripts()
            };
            let report = diff_swfs(&a, &b, &opts).unwrap();
            assert_eq!(
                report.summary.modified, 1,
                "{deobfuscate}/{script_mode:?}: {report:#?}"
            );
        }
    }
}
