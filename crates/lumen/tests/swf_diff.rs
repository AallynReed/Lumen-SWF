#[path = "support/swf_diff.rs"]
mod support;

use lumen::abc::decomp::BigStackPool;
use lumen::abc::{ns_kind, pool, Abc, Class, Exception, Instance, Script, Trait, TraitData};
use lumen::diff::{
    diff_swfs, diff_swfs_with_pool, write_json, write_stat, write_unified, AssetChange, CodeViewKind, DiffKind,
    DiffOptions, DiffReport, FallbackReason, RenderOptions, ScriptChange, ScriptMode,
    SemanticVerdict, UnitDiff,
};
use lumen::export::Kind;
use lumen::tags::code;
use lumen::{Swf, Tag};
use support::{binary, export_name, method};

fn swf(rate: f32, tags: Vec<Tag>) -> Swf {
    support::build_swf(10, rate, 1, tags)
}

fn rdf_metadata(date: &str) -> Vec<u8> {
    let mut xml = format!("<rdf:RDF><rdf:Description><dc:date>{date}</dc:date></rdf:Description></rdf:RDF>").into_bytes();
    xml.push(0);
    xml
}

#[test]
fn compares_header_and_aligns_binary_assets_by_name_and_content() {
    let old = swf(
        24.0,
        vec![
            binary(3, b"same"),
            binary(7, b"old bytes"),
            export_name(7, "payload"),
        ],
    );
    let new = swf(
        30.0,
        vec![
            binary(4, b"same"),
            binary(8, b"new bytes"),
            export_name(8, "payload"),
        ],
    );
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    assert!(
        report
            .header
            .iter()
            .any(|field| field.old == "24" && field.new == "30"),
        "{:?}",
        report.header
    );
    assert_eq!(report.summary.non_semantic_suppressed, 2);
    assert_eq!(report.assets.len(), 1);
    assert_eq!(report.assets[0].key, "payload");
    assert!(matches!(
        report.assets[0].change,
        AssetChange::Modified {
            old_id: Some(7),
            new_id: Some(8),
            ..
        }
    ));
    let opts = DiffOptions {
        kinds: [DiffKind::Export(Kind::BinaryData)].into(),
        show_non_semantic: true,
        ..Default::default()
    };
    let shown = diff_swfs(&old, &new, &opts).unwrap();
    assert!(shown.header.is_empty());
    assert!(shown.assets.iter().any(|asset| matches!(
        asset.change,
        AssetChange::IdShifted {
            old_id: 3,
            new_id: 4,
            ..
        }
    )));
}

fn as3(class: &str, body: &[u8], reorder_methods: bool) -> Swf {
    let mut abc = Abc::empty();
    let early = reorder_methods.then(|| method(&mut abc, body));
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let run = early.unwrap_or_else(|| method(&mut abc, body));
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let name = pool::qname(&mut abc, package, class);
    let run_name = pool::qname(&mut abc, package, "run");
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
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    let mut bytes = vec![0; 5];
    bytes.extend(abc.to_bytes());
    swf(24.0, vec![Tag::new(code::DO_ABC2, bytes)])
}

fn scripts() -> DiffOptions {
    DiffOptions {
        kinds: [DiffKind::Export(Kind::Scripts)].into(),
        ..Default::default()
    }
}

fn only_unit(report: &DiffReport) -> &UnitDiff {
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("{report:#?}")
    };
    assert_eq!(units.len(), 1, "{report:#?}");
    &units[0]
}

#[test]
fn skips_relocated_method_indices_and_normalizes_registers_and_offsets() {
    let code = [0x24, 7, 0xd5, 0x10, 0, 0, 0, 0xd1, 0x48];
    let old = as3("Test", &code, false);
    let reordered = as3("Test", &code, true);
    let opts = scripts();
    let same = diff_swfs(&old, &reordered, &opts).unwrap();
    assert!(!same.has_differences(), "{same:#?}");
    assert_eq!(same.summary.non_semantic_suppressed, 0);

    let new_code = [0x02, 0x24, 7, 0xd6, 0x10, 1, 0, 0, 0x02, 0xd2, 0x48];
    let new = as3("Test", &new_code, true);
    let hidden = diff_swfs(&old, &new, &opts).unwrap();
    assert!(!hidden.has_differences(), "{hidden:#?}");
    assert_eq!(hidden.summary.non_semantic_suppressed, 1);

    let shown = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            show_non_semantic: true,
            ..opts.clone()
        },
    )
    .unwrap();
    assert_eq!(only_unit(&shown).verdict, SemanticVerdict::NonSemantic);
    assert!(only_unit(&shown)
        .views
        .iter()
        .any(|view| !view.hunks.is_empty()));
    let strict = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..opts
        },
    )
    .unwrap();
    let unit = only_unit(&strict);
    assert_eq!(unit.name, "static run");
    assert_eq!(unit.views[0].kind, CodeViewKind::RawPcode);
    assert!(!unit.views[0].hunks.is_empty());
}

#[test]
fn auto_emits_actionscript_for_a_healthy_changed_body() {
    let old = as3("Test", &[0x24, 7, 0x48], false);
    let new = as3("Test", &[0x24, 8, 0x48], true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    let unit = only_unit(&report);
    assert_eq!(unit.name, "static run");
    assert_eq!(
        unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        }
    );
    assert_eq!(unit.views[0].kind, CodeViewKind::As);
    assert_eq!(unit.views[0].fallback, None);
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(
        text.lines().any(|line| line
            .strip_prefix('-')
            .is_some_and(|s| s.trim() == "return 7;")),
        "{text}"
    );
    assert!(
        text.lines().any(|line| line
            .strip_prefix('+')
            .is_some_and(|s| s.trim() == "return 8;")),
        "{text}"
    );
}

#[test]
fn degraded_body_falls_back_and_parallel_text_is_identical() {
    let old = as3("Test", &[0x24, 7, 0x48], false);
    let new = as3("Test", &[0xd0, 0x30, 0x2d, 0x80], false);
    let opts = scripts();
    let one = BigStackPool::new(1, 32 << 20).unwrap();
    let four = BigStackPool::new(4, 32 << 20).unwrap();
    let report = diff_swfs(&old, &new, &opts).unwrap();
    let unit = only_unit(&report);
    assert_eq!(unit.views[0].kind, CodeViewKind::NormalizedPcode);
    assert_eq!(unit.views[0].fallback, Some(FallbackReason::NewDegraded));
    assert_eq!(report.summary.fallback_to_pcode, 1);
    let runs = [
        ("serial", diff_swfs(&old, &new, &opts).unwrap()),
        ("pool_1", diff_swfs_with_pool(&one, &old, &new, &opts).unwrap()),
        ("pool_4_first", diff_swfs_with_pool(&four, &old, &new, &opts).unwrap()),
        ("pool_4_reuse", diff_swfs_with_pool(&four, &old, &new, &opts).unwrap()),
    ];
    for (label, repeated) in runs {
        assert_eq!(report, repeated, "{label} diverged from baseline");
        for render in [
            |r: &DiffReport, out: &mut Vec<u8>| write_unified(r, out, &RenderOptions::default()),
            |r: &DiffReport, out: &mut Vec<u8>| write_stat(r, out, &RenderOptions::default()),
        ] {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            render(&report, &mut a).unwrap();
            render(&repeated, &mut b).unwrap();
            assert_eq!(a, b, "{label} render diverged");
            assert!(!a.contains(&b'\r') && !a.contains(&0x1b));
        }
    }
    fn public_payload<T: Send + Sync + serde::Serialize>(_: &T) {}
    public_payload(&report);
}

#[test]
fn fuzzy_renames_can_be_disabled_and_filters_follow_both_names() {
    let old = as3("Before", &[0x24, 7, 0x48], false);
    let new = as3("After", &[0x24, 8, 0x48], true);
    let opts = DiffOptions {
        filter: Some("demo.Bef*".into()),
        ..scripts()
    };
    let paired = diff_swfs(&old, &new, &opts).unwrap();
    assert_eq!(paired.summary.renamed, 1, "{paired:#?}");
    assert!(
        matches!(&paired.scripts[0].change, ScriptChange::Renamed { old_key, new_key, similarity_bps: 10_000, .. } if old_key == "demo.Before" && new_key == "demo.After")
    );
    let split = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            rename_threshold_bps: 0,
            ..DiffOptions::default()
        },
    )
    .unwrap();
    assert_eq!(
        (
            split.summary.removed,
            split.summary.added,
            split.summary.renamed
        ),
        (1, 1, 0)
    );
}

#[test]
fn unchanged_binding_id_is_not_emitted_when_its_asset_changes() {
    let old = swf(24.0, vec![binary(7, b"old"), export_name(7, "assets.Item")]);
    let new = swf(24.0, vec![binary(7, b"new"), export_name(7, "assets.Item")]);
    for show_non_semantic in [false, true] {
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                kinds: [DiffKind::Bindings, DiffKind::Export(Kind::BinaryData)].into(),
                show_non_semantic,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(report.bindings.is_empty(), "{report:#?}");
        assert_eq!(report.summary.modified, 1, "only the asset changes: {report:#?}");
    }
}

#[test]
fn filter_hit_suppresses_global_fields_in_json_stat_and_text() {
    let old = swf(
        24.0,
        vec![
            Tag::new(code::METADATA, rdf_metadata("old")),
            as3("Before", &[0x24, 7, 0x48], false).timeline.tags[0].clone(),
        ],
    );
    let new = swf(
        30.0,
        vec![
            Tag::new(code::METADATA, rdf_metadata("new")),
            as3("After", &[0x24, 8, 0x48], true).timeline.tags[0].clone(),
        ],
    );
    let report = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            filter: Some("demo.Before".into()),
            ..DiffOptions::default()
        },
    )
    .unwrap();
    assert_eq!(report.summary.renamed, 1, "{report:#?}");
    assert!(report.header.is_empty(), "{report:#?}");
    assert!(report.swf.is_empty(), "{report:#?}");

    let mut json = Vec::new();
    write_json(&report, &mut json, &RenderOptions::default()).unwrap();
    let json = String::from_utf8(json).unwrap();
    assert!(!json.contains("frame rate"), "{json}");
    assert!(!json.contains("dc:date"), "{json}");
    assert!(json.contains("demo.After"), "{json}");

    let mut stat = Vec::new();
    write_stat(&report, &mut stat, &RenderOptions::default()).unwrap();
    let stat = String::from_utf8(stat).unwrap();
    assert!(!stat.contains("header changes"), "{stat}");
    assert!(!stat.contains("swf changes"), "{stat}");
    assert!(!unified_text(&report).contains("[header]"));
}

#[test]
fn explicit_swf_filter_preserves_metadata_for_json_and_stat() {
    let old = swf(
        24.0,
        vec![
            Tag::new(code::METADATA, rdf_metadata("old")),
            as3("Alpha", &[0x24, 1, 0x48], false).timeline.tags[0].clone(),
            as3("Beta", &[0x24, 3, 0x48], false).timeline.tags[0].clone(),
        ],
    );
    let new = swf(
        30.0,
        vec![
            Tag::new(code::METADATA, rdf_metadata("new")),
            as3("Alpha", &[0x24, 2, 0x48], false).timeline.tags[0].clone(),
            as3("Beta", &[0x24, 4, 0x48], false).timeline.tags[0].clone(),
        ],
    );
    // Explicit `--kinds swf` preserves SWF metadata even with a filter present, while excluding
    // header changes.
    for pattern in ["metadata", "metadata*"] {
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                kinds: [DiffKind::Swf].into(),
                filter: Some(pattern.into()),
                include_hunks: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(report.swf.iter().any(|f| f.field == "metadata.dc:date"), "{report:#?}");
        assert!(report.header.is_empty(), "{report:#?}");
        let mut json = Vec::new();
        write_json(&report, &mut json, &RenderOptions::default()).unwrap();
        assert!(String::from_utf8(json).unwrap().contains("metadata.dc:date"));
        let mut stat = Vec::new();
        write_stat(&report, &mut stat, &RenderOptions::default()).unwrap();
        assert!(String::from_utf8(stat).unwrap().contains("swf changes"));
    }

    // Matching filter selects only the matching script key and suppresses global header/swf.
    let matched = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            filter: Some("demo.Alp*".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(matched.scripts.len(), 1, "{matched:#?}");
    assert_eq!(matched.scripts[0].key, "demo.Alpha", "{matched:#?}");
    assert!(matched.header.is_empty() && matched.swf.is_empty(), "{matched:#?}");

    // Non-matching filter excludes every script as well as global header/swf.
    let unmatched = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            filter: Some("demo.Gamma*".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!unmatched.has_differences(), "{unmatched:#?}");
}

#[test]
fn avm1_compares_all_reachable_pools_at_a_branch_merge() {
    let action = |code: u8, payload: &[u8]| {
        let mut record = vec![code];
        record.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        record.extend_from_slice(payload);
        record
    };
    let pool = |value: &str| {
        let mut payload = vec![1, 0];
        payload.extend_from_slice(value.as_bytes());
        payload.push(0);
        action(0x88, &payload)
    };
    let movie = |alternate: &str| {
        let mut code = pool("first");
        code.extend(action(0x96, b"\0chooseAlt\0"));
        code.push(0x1c); // GetVariable
        let mut merge = action(0x96, &[8, 0]); // Push constant0
        merge.extend([0x26, 0x00]); // Trace; End
        let alternate = pool(alternate);
        code.extend(action(0x9d, &(merge.len() as i16).to_le_bytes()));
        let back = -((merge.len() + alternate.len() + 5) as i16);
        code.extend(merge);
        code.extend(alternate);
        code.extend(action(0x99, &back.to_le_bytes()));
        swf(24.0, vec![Tag::new(code::DO_ACTION, code)])
    };
    let old = movie("alpha");
    let new = movie("bravo");
    for (label, opts, expected_view) in [
        (
            "auto",
            DiffOptions {
                context_lines: 32,
                ..scripts()
            },
            CodeViewKind::NormalizedPcode,
        ),
        (
            "auto_show_non_semantic",
            DiffOptions {
                show_non_semantic: true,
                context_lines: 32,
                ..scripts()
            },
            CodeViewKind::NormalizedPcode,
        ),
        (
            "pcode",
            DiffOptions {
                script_mode: ScriptMode::Pcode,
                context_lines: 32,
                ..scripts()
            },
            CodeViewKind::RawPcode,
        ),
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        let unit = only_unit(&report);
        assert!(
            matches!(unit.verdict, SemanticVerdict::Changed { body: true, .. }),
            "{label}: {report:#?}"
        );
        assert_eq!(
            unit.views.iter().map(|v| v.kind).collect::<Vec<_>>(),
            vec![expected_view],
            "{label}: {unit:#?}"
        );
        let text = unified_text(&report);
        assert!(
            text.contains("ConstantPool \"first\"")
                && text.contains("ConstantPool \"alpha\"")
                && text.contains("ConstantPool \"bravo\""),
            "{label}: both reachable pools must be visible: {text}"
        );
    }
}

#[test]
fn exact_rename_matching_distinguishes_reversed_operands() {
    let combined = |items: [(&str, u8, u8); 2]| {
        let tags = items
            .into_iter()
            .flat_map(|(name, left, right)| {
                as3(name, &[0x24, left, 0x24, right, 0xa1, 0x48], false)
                    .timeline
                    .tags
                    .into_iter()
                    .filter(|tag| tag.code == code::DO_ABC2)
            })
            .collect();
        swf(24.0, tags)
    };
    let old = combined([("A", 7, 2), ("B", 2, 7)]);
    let new = combined([("C", 2, 7), ("D", 7, 2)]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    let mut pairs: Vec<_> = report
        .scripts
        .iter()
        .map(|script| match &script.change {
            ScriptChange::Renamed {
                old_key,
                new_key,
                units,
                ..
            } => {
                assert!(units.is_empty(), "{units:#?}");
                (old_key.as_str(), new_key.as_str())
            }
            other => panic!("{other:#?}"),
        })
        .collect();
    pairs.sort_unstable();
    assert_eq!(pairs, [("demo.A", "demo.D"), ("demo.B", "demo.C")]);
}

#[test]
fn rename_matching_handles_recursive_method_references() {
    let old = as3("Before", &[0x40, 3, 0x48], false);
    let new = as3("After", &[0x40, 0, 0x48], true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(report.summary.renamed, 1, "{report:#?}");
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    assert_eq!(
        report.summary.non_semantic_suppressed, 1,
        "relocated recursive method index must normalize and fold as 1 suppressed unit: {report:#?}"
    );
    match &report.scripts[0].change {
        ScriptChange::Renamed {
            old_key,
            new_key,
            similarity_bps,
            units,
            ..
        } => {
            assert_eq!(old_key, "demo.Before");
            assert_eq!(new_key, "demo.After");
            assert_eq!(
                *similarity_bps, 10_000,
                "recursive method reference must lock via exact canonical match, not fuzzy fallback"
            );
            assert!(units.is_empty(), "{units:#?}");
        }
        other => panic!("expected Renamed, got {other:#?}"),
    }
}

#[test]
fn clip_action_edits_do_not_also_change_frame_assets() {
    use lumen::action::compile::{compile, Target};

    let movie = |text: &str, depth: u16| {
        let actions = compile(text, 10, Target::Actions, &[], None)
            .unwrap()
            .actions
            .to_bytes();
        let load = (1u32 << 24).to_be_bytes();
        let mut place = vec![0x81]; // Move an existing placement with clip actions.
        place.extend(depth.to_le_bytes());
        place.extend([0, 0]); // Reserved.
        place.extend(load); // All clip events.
        place.extend(load); // onClipEvent(load).
        place.extend((actions.len() as u32).to_le_bytes());
        place.extend(actions);
        place.extend([0; 4]);
        swf(24.0, vec![Tag::new(code::PLACE_OBJECT2, place)])
    };
    let old = movie("trace(\"before\");", 1);
    let new = movie("trace(\"a longer replacement\");", 1);
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    assert!(report.assets.is_empty(), "{report:#?}");
    let moved = movie("trace(\"a longer replacement\");", 2);
    let report = diff_swfs(&new, &moved, &DiffOptions::default()).unwrap();
    assert!(
        report.assets.iter().any(|asset| asset.kind == Kind::Frames),
        "{report:#?}"
    );
}

#[test]
fn matches_avm1_frame_scripts_and_renders_the_actionscript_view() {
    use lumen::action::compile::{compile, Target};
    let movie = |text: &str| {
        let actions = compile(text, 10, Target::Actions, &[], None)
            .unwrap()
            .actions
            .to_bytes();
        swf(24.0, vec![Tag::new(code::DO_ACTION, actions)])
    };
    let old = movie("trace(\"before\");");
    let new = movie("trace(\"after\");");
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    let unit = only_unit(&report);
    assert_eq!(report.scripts[0].key, "frame_1/DoAction");
    assert_eq!(
        unit.views.iter().map(|v| v.kind).collect::<Vec<_>>(),
        [CodeViewKind::As]
    );
    assert!(unit.views.iter().all(|v| !v.hunks.is_empty()));
}

fn unified_text(report: &DiffReport) -> String {
    let mut text = Vec::new();
    write_unified(report, &mut text, &RenderOptions::default()).unwrap();
    String::from_utf8(text).unwrap()
}

// ---------------------------------------------------------------------------
// AS3 exception tables.
// ---------------------------------------------------------------------------

fn as3_with_exceptions_setup(
    class: &str,
    body: &[u8],
    make_exceptions: impl FnOnce(&mut Abc, usize) -> Vec<Exception>,
) -> Swf {
    let mut abc = Abc::empty();
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let run = method(&mut abc, body);
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let name = pool::qname(&mut abc, package, class);
    let run_name = pool::qname(&mut abc, package, "run");
    abc.bodies[run].exceptions = make_exceptions(&mut abc, package);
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
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    let mut bytes = vec![0; 5];
    bytes.extend(abc.to_bytes());
    swf(24.0, vec![Tag::new(code::DO_ABC2, bytes)])
}

fn as3_with_exceptions(class: &str, body: &[u8], exceptions: Vec<Exception>) -> Swf {
    as3_with_exceptions_setup(class, body, |_, _| exceptions)
}

/// Changing a catch handler's type, variable, bounds, or target is a body change, not a
/// non-semantic one: the exception table is part of the method's semantics.
#[test]
fn exception_table_edits_are_semantic_changes() {
    use lumen::abc::pool as p;
    // Offsets: 0:getlocal0, 1:pushscope, 2:throw, 3:pushbyte 1 (2B), 5:returnvalue,
    //          6:pushbyte 2 (2B, catch handler), 8:returnvalue.
    let body = &[0xd0, 0x30, 0x03, 0x24, 1, 0x48, 0x24, 2, 0x48];
    // Both sides carry identical instruction bytes; only the exception table is mutated.
    let plain = as3_with_exceptions("Test", body, vec![]);
    let untyped = as3_with_exceptions(
        "Test",
        body,
        vec![Exception {
            start: 2,
            end: 6,
            target: 6,
            type_name: 0,
            var_name: 0,
        }],
    );
    let opts = scripts();
    let pcode_opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };

    // Same code, an exception row appearing: a body change in both Auto (AS) and Pcode.
    let report = diff_swfs(&plain, &untyped, &opts).unwrap();
    let unit = only_unit(&report);
    assert_eq!(
        unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "{report:#?}"
    );
    let text = unified_text(&report);
    assert!(
        text.contains("try") && text.contains("catch("),
        "expected try/catch block in Auto AS diff: {text}"
    );
    let pcode_added = diff_swfs(&plain, &untyped, &pcode_opts).unwrap();
    let pcode_added_text = unified_text(&pcode_added);
    assert!(
        pcode_added_text.contains("catch * * from ofs0002 to ofs0006 in ofs0006"),
        "expected exact protected range and handler offset in p-code diff: {pcode_added_text}"
    );

    // Changing the catch type to `demo.Error` and binding `err` in the SAME ABC pool:
    // verify the full type, variable name, and protected range/target appear in both modes.
    let typed_name = as3_with_exceptions_setup("Test", body, |abc, ns| {
        let error_ty = p::qname(abc, ns, "Error");
        let empty_ns = p::ns(abc, ns_kind::PACKAGE, "");
        let err_var = p::qname(abc, empty_ns, "err");
        vec![Exception {
            start: 2,
            end: 6,
            target: 6,
            type_name: error_ty,
            var_name: err_var,
        }]
    });
    let report = diff_swfs(&untyped, &typed_name, &opts).unwrap();
    let unit = only_unit(&report);
    assert_eq!(
        unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "{report:#?}"
    );
    let typed_text = unified_text(&report);
    assert!(
        typed_text.contains("catch(err:Error)"),
        "expected demo.Error catch binding `err:Error` in Auto diff: {typed_text}"
    );
    let typed_pcode = diff_swfs(&untyped, &typed_name, &pcode_opts).unwrap();
    let typed_pcode_lines: Vec<String> = only_unit(&typed_pcode)
        .views
        .iter()
        .flat_map(|v| &v.hunks)
        .flat_map(|h| &h.lines)
        .filter_map(|l| match l {
            lumen::diff::DiffLine::Insert(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert!(
        typed_pcode_lines.iter().any(|t| {
            t.contains("catch QName(PackageNamespace(\"demo\"),\"Error\")")
                && t.contains("QName(PackageNamespace(\"\"),\"err\")")
                && t.contains("from ofs0002 to ofs0006 in ofs0006")
        }),
        "expected full demo.Error type, err var, and protected range in p-code diff: {typed_pcode_lines:#?}"
    );

    // Moving only the handler target from offset 6 (pushbyte 2) to offset 8 (returnvalue):
    // still a body change, and the target moves from ofs0006 to ofs0008 while the protected
    // range stays ofs0002..ofs0006.
    let moved = as3_with_exceptions(
        "Test",
        body,
        vec![Exception {
            start: 2,
            end: 6,
            target: 8,
            type_name: 0,
            var_name: 0,
        }],
    );
    let report = diff_swfs(&untyped, &moved, &opts).unwrap();
    let unit = only_unit(&report);
    assert_eq!(
        unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "{report:#?}"
    );
    let moved_pcode = diff_swfs(&untyped, &moved, &pcode_opts).unwrap();
    let moved_lines: Vec<(char, &str)> = only_unit(&moved_pcode)
        .views
        .iter()
        .flat_map(|v| &v.hunks)
        .flat_map(|h| &h.lines)
        .map(|l| match l {
            lumen::diff::DiffLine::Context(t) => (' ', t.as_str()),
            lumen::diff::DiffLine::Delete(t) => ('-', t.as_str()),
            lumen::diff::DiffLine::Insert(t) => ('+', t.as_str()),
        })
        .collect();
    assert!(
        moved_lines
            .iter()
            .any(|(op, t)| *op == '-' && t.contains("catch * * from ofs0002 to ofs0006 in ofs0006"))
            && moved_lines.iter().any(|(op, t)| {
                *op == '+' && t.contains("catch * * from ofs0002 to ofs0006 in ofs0008")
            }),
        "handler target move must shift in ofs0006 -> in ofs0008 while keeping from ofs0002 to ofs0006: {moved_lines:#?}"
    );

    // A corrupt exception table (bounds/target outside the code, plus a missing type
    // reference) must stay a visible difference and must never panic. The protected range and
    // handler offsets appear verbatim in the raw p-code view.
    let corrupt = as3_with_exceptions(
        "Test",
        body,
        vec![
            Exception {
                start: 99,
                end: 400,
                target: 300,
                type_name: 77,
                var_name: 88,
            },
            Exception {
                start: 0,
                end: 0,
                target: 0,
                type_name: 0,
                var_name: 0,
            },
        ],
    );
    let corrupt_report = diff_swfs(&untyped, &corrupt, &opts).unwrap();
    let corrupt_unit = only_unit(&corrupt_report);
    assert_eq!(
        corrupt_unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "corrupt exception table must remain visible: {corrupt_report:#?}"
    );
    let corrupt_pcode = diff_swfs(&untyped, &corrupt, &pcode_opts).unwrap();
    let corrupt_text = unified_text(&corrupt_pcode);
    assert!(
        corrupt_text.contains("from ofs0063") && corrupt_text.contains("to ofs0190"),
        "corrupt protected range stays raw in the p-code view: {corrupt_text}"
    );
    // The reverse direction and an exception-free self comparison over the corrupt table
    // both stay panic-free.
    let _ = diff_swfs(&corrupt, &untyped, &opts).unwrap();
    let corrupt_self = diff_swfs(&corrupt, &corrupt, &opts).unwrap();
    assert!(!corrupt_self.has_differences(), "{corrupt_self:#?}");
}

/// Two bodies whose only difference is where the shared catch target lands (an inserted
/// erased `nop` before the handler) normalize to the same text: the catch row's target label
/// follows the handler, not the raw offset, so the pair reads as a suppressed non-semantic
/// difference at most — the inserted nop never surfaces as an exception-table change.
#[test]
fn exception_catch_target_label_follows_handler_across_inserted_nops() {
    // throw; returnvalue ; handler: returnvalue — target at 2.
    let old = as3_with_exceptions(
        "Test",
        &[0x03, 0x48, 0x48],
        vec![Exception {
            start: 0,
            end: 2,
            target: 2,
            type_name: 0,
            var_name: 0,
        }],
    );
    // The same, with a real `nop` inserted before the handler: the catch target moves to 3.
    let new = as3_with_exceptions(
        "Test",
        &[0x03, 0x48, 0x02, 0x48],
        vec![Exception {
            start: 0,
            end: 2,
            target: 3,
            type_name: 0,
            var_name: 0,
        }],
    );
    let opts = scripts();
    let report = diff_swfs(&old, &new, &opts).unwrap();
    // The catch row must name the same label on both sides (the handler's normalized
    // position), so the inserted nop does not surface as an exception-table change: the
    // whole pair normalizes equal and only the suppressed-non-semantic counter moves.
    assert!(
        !report.has_differences(),
        "the moved handler surfaced as a difference: {report:#?}"
    );
    assert_eq!(report.summary.non_semantic_suppressed, 1, "{report:#?}");
}

// ---------------------------------------------------------------------------
// AS1/2 illegal jumps.
// ---------------------------------------------------------------------------

fn avm1(actions: Vec<u8>) -> Swf {
    swf(24.0, vec![Tag::new(code::DO_ACTION, actions)])
}

fn push_str(s: &str) -> Vec<u8> {
    // Push (0x96) + u16 content length; content = type 0 (string) + the null-terminated text.
    let content: Vec<u8> = [0].iter().copied().chain(s.bytes()).chain([0]).collect();
    let mut v = vec![0x96];
    v.extend((content.len() as u16).to_le_bytes());
    v.extend(content);
    v
}

/// An AVM1 `Jump` whose target lies outside the action list must stay visible in the diff
/// output (damaged bytecode is kept visible, never silently normalized to a legal shape), and
/// the two encodings of "legal target = next action" vs "illegal target past the end" must
/// remain distinguishable in both normalized and strict views.
#[test]
fn avm1_illegal_jumps_stay_visible_and_distinguishable() {
    // Push "a"; Jump +100 (past the end); Push "b"; End.
    let mut illegal = push_str("a");
    illegal.extend([0x99, 0x02, 0x00, 0x64, 0x00]); // Jump, offset +100
    illegal.extend(push_str("b"));
    illegal.push(0x00);
    // Push "a"; Jump +0 (to the next action); Push "b"; End.
    let mut legal = push_str("a");
    legal.extend([0x99, 0x02, 0x00, 0x00, 0x00]); // Jump, offset 0
    legal.extend(push_str("b"));
    legal.push(0x00);

    let pcode_opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let (old, new) = (avm1(legal.clone()), avm1(illegal.clone()));
    let pcode_report = diff_swfs(&old, &new, &pcode_opts).unwrap();
    let pcode_unit = only_unit(&pcode_report);
    assert_eq!(
        pcode_unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "{pcode_report:#?}"
    );
    assert_eq!(pcode_unit.views[0].kind, CodeViewKind::RawPcode);
    let pcode_text = unified_text(&pcode_report);
    assert!(
        pcode_text
            .lines()
            .any(|l| l.starts_with('-') && l.contains("Jump loc"))
            && pcode_text
                .lines()
                .any(|l| l.starts_with('+') && l.contains("Jump invalid-ofs")),
        "p-code diff must show legal Jump loc... vs Jump invalid-ofs...: {pcode_text}"
    );

    let auto_report = diff_swfs(&old, &new, &scripts()).unwrap();
    let auto_unit = only_unit(&auto_report);
    assert_eq!(
        auto_unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "{auto_report:#?}"
    );
    assert!(
        !auto_unit.views[0].hunks.is_empty(),
        "auto diff must emit hunks for reachable vs skipped code: {auto_unit:#?}"
    );

    // When the AS text is identical (jump directly to End vs past End), Auto must still catch
    // the illegal jump via NormalizedPcode with explicit legal label vs invalid-ofs marker.
    let mut legal_end = push_str("a");
    legal_end.extend([0x99, 0x02, 0x00, 0x00, 0x00, 0x00]); // Jump +0; End
    let mut illegal_end = push_str("a");
    illegal_end.extend([0x99, 0x02, 0x00, 0x64, 0x00, 0x00]); // Jump +100; End
    let auto_same_as = diff_swfs(&avm1(legal_end.clone()), &avm1(illegal_end.clone()), &scripts()).unwrap();
    let auto_same_unit = only_unit(&auto_same_as);
    assert_eq!(
        auto_same_unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "{auto_same_as:#?}"
    );
    assert_eq!(
        auto_same_unit.views[0].kind,
        CodeViewKind::NormalizedPcode,
        "identical AS with illegal jump must surface via NormalizedPcode: {auto_same_unit:#?}"
    );
    let auto_text = unified_text(&auto_same_as);
    assert!(
        auto_text
            .lines()
            .any(|l| l.starts_with('-') && l.contains("Jump L0"))
            && auto_text
                .lines()
                .any(|l| l.starts_with('+') && l.contains("Jump invalid-ofs")),
        "auto diff must show legal Jump L0 vs Jump invalid-ofs...: {auto_text}"
    );
    // The reverse direction and the self case stay clean: no panic, no bogus difference.
    let reverse = diff_swfs(&avm1(illegal_end.clone()), &avm1(legal_end), &scripts()).unwrap();
    let reverse_unit = only_unit(&reverse);
    assert_eq!(
        reverse_unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "{reverse:#?}"
    );
    let reverse_text = unified_text(&reverse);
    assert!(
        reverse_text
            .lines()
            .any(|l| l.starts_with('-') && l.contains("Jump invalid-ofs"))
            && reverse_text
                .lines()
                .any(|l| l.starts_with('+') && l.contains("Jump L0")),
        "reverse auto diff must mirror legal vs illegal jump: {reverse_text}"
    );
    let report = diff_swfs(&avm1(illegal.clone()), &avm1(illegal), &scripts()).unwrap();
    assert!(
        !report.has_differences(),
        "an illegal jump is not stable under self-diff: {report:#?}"
    );
}

#[test]
fn avm1_distinguishes_bad_targets_in_nonzero_action_records() {
    let movie = |offset: i16| {
        let mut body = vec![1, 0, 0x99, 2, 0];
        body.extend(offset.to_le_bytes());
        body.extend(push_str("next"));
        body.push(0);
        swf(24.0, vec![Tag::new(code::DO_INIT_ACTION, body)])
    };
    for (old, new, expected) in [
        (256, 512, "invalid-ofs"),
        (-12, -13, "invalid-neg-"),
        (1, 2, "invalid-mid"),
    ] {
        // P-code tier: the jump target renders verbatim, whichever direction it moved.
        let opts = DiffOptions {
            script_mode: ScriptMode::Pcode,
            ..scripts()
        };
        let report = diff_swfs(&movie(old), &movie(new), &opts).unwrap();
        assert!(report.has_differences(), "{old} vs {new}: {report:#?}");
        let output = unified_text(&report);
        assert!(
            output
                .lines()
                .any(|line| line.starts_with('-') && line.contains(expected)),
            "{output}"
        );
        assert!(
            output
                .lines()
                .any(|line| line.starts_with('+') && line.contains(expected)),
            "{output}"
        );
    }
}

// ---------------------------------------------------------------------------
// Implicit `arguments`/`rest` slots.
// ---------------------------------------------------------------------------

fn as3_flags(class: &str, body: &[u8], flags: u8, params: usize) -> Swf {
    let mut abc = Abc::empty();
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let run = method(&mut abc, body);
    abc.methods[run].flags = flags;
    abc.methods[run].param_types = vec![0; params];
    // Keep every register the fixture can read legal: params + this + one implicit slot
    // plus a local after it (e.g. getlocal4 under two params with NEED_ARGUMENTS).
    abc.bodies[run].max_regs = (params + 3).max(4);
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let name = pool::qname(&mut abc, package, class);
    let run_name = pool::qname(&mut abc, package, "run");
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
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    let mut bytes = vec![0; 5];
    bytes.extend(abc.to_bytes());
    swf(24.0, vec![Tag::new(code::DO_ABC2, bytes)])
}

/// The register that carries `arguments` (NEED_ARGUMENTS) or `...rest` (NEED_REST) is part of
/// the activation layout: normalized p-code must name it after the declared parameters, and
/// two methods that differ only in that flag must not compare equal.
#[test]
fn implicit_arguments_and_rest_slots_are_named_and_distinguished() {
    // getlocal2; returnvalue — the slot after one declared parameter.
    let body = [0xd2, 0x48];
    let (need_arguments, need_rest) = (0x01, 0x04);
    let opts = scripts();

    let plain = as3_flags("Test", &body, 0, 1);
    let args = as3_flags("Test", &body, need_arguments, 1);
    let rest = as3_flags("Test", &body, need_rest, 1);

    // Same raw slot, different implicit flag: the activation layout changes too (register 2
    // is a temp on the plain side and the arguments slot on the args side), so both the
    // signature flags and the body are semantically different.
    let report = diff_swfs(&plain, &args, &opts).unwrap();
    let unit = only_unit(&report);
    assert_eq!(
        unit.verdict,
        SemanticVerdict::Changed {
            signature: true,
            metadata: false,
            body: true
        },
        "{report:#?}"
    );

    // arguments vs rest on the same slot: both flags and the slot's meaning differ.
    let report = diff_swfs(&args, &rest, &opts).unwrap();
    let unit = only_unit(&report);
    assert_eq!(
        unit.verdict,
        SemanticVerdict::Changed {
            signature: true,
            metadata: false,
            body: true
        },
        "{report:#?}"
    );

    // Sanity of the fixture itself: the implicit-slot bodies survive the SWF round-trip.
    let read_slot = |swf: &Swf| {
        let mut abcs = Vec::new();
        swf.walk(|_, t| {
            if let Some((data, _)) = lumen::abc::tag_abc(t) {
                abcs.push(lumen::abc::Abc::parse(data).unwrap());
            }
        });
        let abc = &abcs[0];
        // Read the fixture's real method id from its run trait instead of assuming the
        // last body ordinal happens to equal that method index.
        let run = abc.classes[0]
            .traits
            .iter()
            .find_map(|t| t.method())
            .expect("run trait method id");
        let body = abc.body(run).expect("run body by method id");
        assert_eq!(body.method, run);
        body.code.to_vec()
    };
    assert_eq!(read_slot(&args), body);
    assert_eq!(read_slot(&rest), body);

    // The semantic tier names the implicit slot directly in the body hunk: the new side
    // reads its register as `arguments` (plain keeps a plain temporary), and plain-vs-rest
    // names it `rest`. Both the signature flags and the changed body line must surface.
    let report = diff_swfs(&plain, &args, &opts).unwrap();
    let text = unified_text(&report);
    assert!(
        text.contains("-return local0;") && text.contains("+return arguments;"),
        "implicit arguments body slot not named in the semantic view: {text}"
    );
    assert!(
        text.lines().any(|line| line == "-signature (*) -> *") && text.contains("[flags 01]"),
        "signature flag change must surface in the semantic view: {text}"
    );
    let report = diff_swfs(&plain, &rest, &opts).unwrap();
    let text = unified_text(&report);
    assert!(
        text.contains("-return local0;") && text.contains("+return rest;"),
        "implicit rest body slot not named in the semantic view: {text}"
    );
    assert!(
        text.lines().any(|line| line == "-signature (*) -> *") && text.contains("[flags 04]"),
        "rest signature flag change must surface in the semantic view: {text}"
    );
    let report = diff_swfs(&args, &rest, &opts).unwrap();
    let text = unified_text(&report);
    assert!(
        text.contains("-return arguments;") && text.contains("+return rest;"),
        "arguments-vs-rest body hunk must show both implicit names: {text}"
    );

    // The raw p-code tier keeps the raw register id on both sides, so the flag change is
    // what the signature hunks carry.
    let raw_opts = DiffOptions {
        script_mode: ScriptMode::Pcode,
        ..scripts()
    };
    let report = diff_swfs(&plain, &args, &raw_opts).unwrap();
    let text = unified_text(&report);
    assert!(
        text.contains("getlocal2"),
        "the raw register stays verbatim: {text}"
    );
    assert_eq!(report.mode, lumen::diff::ReportMode::Pcode, "{report:#?}");
}

/// Register renumbering must not absorb an implicit-slot move: a body that reads the
/// `arguments` slot (params + 1) is not interchangeable with one that reads the slot after
/// `arguments` (params + 2), even though both are "a register after the parameters".
#[test]
fn implicit_slot_shift_is_not_absorbed_by_register_normalization() {
    let need_arguments = 0x01;
    // One parameter: getlocal2 reads the `arguments` slot.
    let args_body = [0xd2, 0x48];
    // Two parameters: the `arguments` slot is register 3, so getlocal 4 reads the slot
    // after `arguments` — a different slot, so the texts must differ.
    let after_args_body = [0x62, 0x04, 0x48];
    let old = as3_flags("Test", &args_body, need_arguments, 1);
    let new = as3_flags("Test", &after_args_body, need_arguments, 2);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    let unit = only_unit(&report);
    assert_eq!(
        unit.verdict,
        SemanticVerdict::Changed {
            signature: true,
            metadata: false,
            body: true
        },
        "{report:#?}"
    );
    assert!(
        unit.views.iter().all(|v| !v.hunks.is_empty()),
        "the implicit-slot shift produced no hunks: {unit:#?}"
    );
}

#[cfg(test)]
mod abc_fixture_validation_tests {
    use super::{code, support};
    use super::support::abc_validate::{
        self, AbcFixtureDefectKind as Defect, assert_deliberately_invalid_abc_fixture,
        assert_valid_abc_fixture,
    };
    use lumen::abc::{Abc, Exception, MethodBody, MethodInfo};

    fn abc_with_body(code: &[u8], exceptions: Vec<Exception>) -> Abc {
        let mut abc = Abc::empty();
        abc.methods.push(MethodInfo {
            return_type: 0,
            param_types: vec![],
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        abc.body_of.push(Some(0));
        abc.bodies.push(MethodBody {
            max_stack: 4,
            max_regs: 4,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code: code.to_vec(),
            exceptions,
            traits: vec![],
            method: 0,
        });
        abc
    }

    fn defect_kinds(bytes: &[u8]) -> Vec<Defect> {
        let mut out: Vec<_> = abc_validate::validate_abc_fixture(bytes)
            .expect_err("fixture should be rejected")
            .into_iter()
            .map(|d| d.kind)
            .collect();
        out.sort();
        out.dedup();
        out
    }

    #[test]
    fn empty_and_simple_fixtures_validate() {
        assert_valid_abc_fixture(&Abc::empty().to_bytes(), "empty");
        assert_valid_abc_fixture(&abc_with_body(&[0x47], vec![]).to_bytes(), "one return");
    }

    #[test]
    fn shared_entry_helpers_accept_valid_fixtures_and_explicitly_route_defects() {
        let valid = Abc::empty();
        let bytes = support::abc_to_bytes(&valid);
        assert_eq!(bytes, valid.to_bytes());
        assert_eq!(support::do_abc2_tag(0, b"name", &bytes).code, code::DO_ABC2);
        assert_eq!(support::do_abc_tag(&bytes).code, code::DO_ABC);

        let invalid_abc = abc_with_body(&[0x2c, 40, 0x48], vec![]);
        let invalid_bytes = invalid_abc.to_bytes();
        let tag = support::do_abc2_tag_with_defects(
            0,
            b"bad",
            &invalid_bytes,
            "shared entry deliberate operand defect",
            &[Defect::BytecodeOperandIndex],
        );
        assert_eq!(tag.code, code::DO_ABC2);
        let tag = support::do_abc_tag_with_defects(
            b"\xde\xad\xbe\xef",
            "shared entry deliberate malformed payload",
            &[Defect::Malformed],
        );
        assert_eq!(tag.code, code::DO_ABC);

        let panicked = std::panic::catch_unwind(|| support::abc_to_bytes(&invalid_abc)).is_err();
        assert!(panicked, "shared healthy entry must reject invalid ABC bytes");
        let panicked =
            std::panic::catch_unwind(|| support::do_abc2_tag(0, b"", &invalid_bytes)).is_err();
        assert!(panicked, "shared tag entry must reject invalid ABC payloads");
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut bytes = Abc::empty().to_bytes();
        bytes.push(0x00);
        let kinds = defect_kinds(&bytes);
        assert!(kinds.contains(&Defect::TrailingBytes), "{kinds:?}");
    }

    #[test]
    fn truncated_header_and_bad_varints_are_rejected() {
        let valid = Abc::empty().to_bytes();
        assert_eq!(defect_kinds(&valid[..valid.len() - 1]), vec![Defect::Malformed]);

        let mut bad = valid[..4].to_vec();
        bad.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x1f]);
        assert_eq!(defect_kinds(&bad), vec![Defect::Malformed]);

        let mut overlong = valid[..4].to_vec();
        overlong.extend_from_slice(&[0x80, 0x00]);
        assert_eq!(defect_kinds(&overlong), vec![Defect::Malformed]);
    }

    #[test]
    fn out_of_range_operand_indices_are_rejected() {
        let kinds = defect_kinds(&abc_with_body(&[0x2c, 40, 0x48], vec![]).to_bytes());
        assert_eq!(kinds, vec![Defect::BytecodeOperandIndex]);
    }

    #[test]
    fn unknown_and_truncated_instructions_are_rejected() {
        assert_eq!(
            defect_kinds(&abc_with_body(&[0x47, 0x7c], vec![]).to_bytes()),
            vec![Defect::BytecodeDecode]
        );
        assert_eq!(
            defect_kinds(&abc_with_body(&[0x2d], vec![]).to_bytes()),
            vec![Defect::BytecodeDecode]
        );
        assert_eq!(
            defect_kinds(&abc_with_body(&[0x25, 0x80, 0x80, 0x04, 0x47], vec![]).to_bytes()),
            vec![Defect::BytecodeDecode]
        );
    }

    #[test]
    fn branch_targets_must_be_instruction_boundaries() {
        assert_eq!(
            defect_kinds(&abc_with_body(&[0x11, 1, 0, 0, 0x24, 1, 0x47], vec![]).to_bytes()),
            vec![Defect::BranchTarget]
        );
        assert_valid_abc_fixture(
            &abc_with_body(&[0x11, 0, 0, 0, 0x24, 1, 0x47], vec![]).to_bytes(),
            "boundary target",
        );
        assert_eq!(
            defect_kinds(&abc_with_body(&[0x11, 100, 0, 0, 0x47], vec![]).to_bytes()),
            vec![Defect::BranchTarget]
        );
    }

    #[test]
    fn exception_ranges_and_references_are_checked() {
        let code = [0x24, 1, 0x24, 2, 0xa0, 0x48];
        let legal = Exception { start: 0, end: 4, target: 5, type_name: 0, var_name: 0 };
        assert_valid_abc_fixture(&abc_with_body(&code, vec![legal.clone()]).to_bytes(), "boundary exception");
        let mid_end = Exception { end: 3, ..legal };
        assert_eq!(
            defect_kinds(&abc_with_body(&code, vec![mid_end]).to_bytes()),
            vec![Defect::ExceptionRange]
        );
        let out_of_bounds = Exception { start: 99, end: 400, target: 300, type_name: 77, var_name: 88 };
        assert_eq!(
            defect_kinds(&abc_with_body(&code, vec![out_of_bounds]).to_bytes()),
            vec![Defect::ExceptionRange, Defect::ExceptionIndex]
        );
    }

    #[test]
    fn register_and_scope_bounds_are_checked() {
        assert_eq!(
            defect_kinds(&abc_with_body(&[0x62, 4, 0x48], vec![]).to_bytes()),
            vec![Defect::RegisterIndex]
        );
        assert_valid_abc_fixture(&abc_with_body(&[0xd3, 0x48], vec![]).to_bytes(), "getlocal3");
        // getscopeobject has a u8 operand; index 2 exceeds max_scope_depth 2.
        assert_eq!(
            defect_kinds(&abc_with_body(&[0x65, 2, 0x48], vec![]).to_bytes()),
            vec![Defect::ScopeIndex]
        );
        // getscopeobject at scope index 0 is byte-legal; getouterscope uses a u30 operand.
        assert_valid_abc_fixture(&abc_with_body(&[0x65, 0, 0x48], vec![]).to_bytes(), "getscopeobject 0");
        assert_valid_abc_fixture(&abc_with_body(&[0x67, 0, 0x48], vec![]).to_bytes(), "getouterscope 0");
        // With a wide max_scope_depth, a single 0x80 byte is getscopeobject index 128 (u8),
        // while the same bytes as a u30 would swallow the next byte and exceed the limit.
        let wide_scope = |code: &[u8]| {
            let mut abc = abc_with_body(code, vec![]);
            abc.bodies[0].max_scope_depth = 200;
            abc
        };
        assert_valid_abc_fixture(&wide_scope(&[0x65, 0x80, 0x47]).to_bytes(), "getscopeobject u8 128");
        // getouterscope's u30 operand 0xac 0x02 = 300 exceeds 200; reading only the first
        // byte as u8 would accept 172 followed by nop + returnvoid.
        assert_eq!(
            defect_kinds(&wide_scope(&[0x67, 0xac, 0x02, 0x47]).to_bytes()),
            vec![Defect::ScopeIndex]
        );
    }

    #[test]
    fn duplicate_bodies_and_bad_method_references_are_rejected() {
        let mut abc = Abc::empty();
        for _ in 0..2 {
            abc.methods.push(MethodInfo {
                return_type: 0,
                param_types: vec![],
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            });
        }
        abc.body_of.extend([Some(0), None]);
        for _ in 0..2 {
            abc.bodies.push(MethodBody {
                method: 0,
                max_stack: 4,
                max_regs: 4,
                init_scope_depth: 0,
                max_scope_depth: 2,
                code: vec![0x47],
                exceptions: vec![],
                traits: vec![],
            });
        }
        assert!(defect_kinds(&abc.to_bytes()).contains(&Defect::Malformed));

        let mut abc = Abc::empty();
        abc.body_of.push(Some(0));
        abc.bodies.push(MethodBody {
            method: 9,
            max_stack: 4,
            max_regs: 4,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code: vec![0x47],
            exceptions: vec![],
            traits: vec![],
        });
        assert!(defect_kinds(&abc.to_bytes()).contains(&Defect::PoolIndex));
    }

    #[test]
    fn invalid_utf8_strings_are_rejected() {
        let bytes = Abc::empty().to_bytes();
        assert_eq!(&bytes[4..7], &[0, 0, 0]);
        let mut custom = bytes[..7].to_vec();
        custom.push(2);
        custom.push(2);
        custom.extend_from_slice(&[0xff, 0xfe]);
        custom.extend_from_slice(&bytes[7..]);
        assert!(defect_kinds(&custom).contains(&Defect::Malformed));
    }

    #[test]
    fn deliberate_invalid_helper_checks_exact_declared_kinds() {
        let bytes = abc_with_body(&[0x2c, 40, 0x48], vec![]).to_bytes();
        assert_deliberately_invalid_abc_fixture(&bytes, "test fixture", &[Defect::BytecodeOperandIndex]);
        let missing = std::panic::catch_unwind(|| {
            assert_deliberately_invalid_abc_fixture(&bytes, "test fixture", &[Defect::Malformed]);
        });
        assert!(missing.is_err(), "a missing expected kind must panic");
        let clean = std::panic::catch_unwind(|| {
            assert_deliberately_invalid_abc_fixture(&Abc::empty().to_bytes(), "test fixture", &[Defect::Malformed]);
        });
        assert!(clean.is_err(), "valid bytes must not pass the deliberate-invalid helper");
    }
}
