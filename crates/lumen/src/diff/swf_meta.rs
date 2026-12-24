//! Diffing of SWF-level metadata/control tags, symbol/export bindings, and DoABC container metadata.
//!
//! The tag byte layouts live in [`crate::diff::tag_meta`]; this module only decides what the diff
//! reports. Submodules: [`swf`] (control/metadata tags), [`bindings`] (SymbolClass +
//! ExportAssets), and [`abc`] (DoABC container metadata).
//!
//! Asset pairing and binding identity are independent of [`super::ScriptMode`] (`pcode` only
//! changes script-body comparison). `DiffOptions::filter` narrows reported entries but never
//! hides incomplete ABC containers whose contents could not be confirmed; a CLI run with
//! `--exit-code` still returns 2 when any incomplete diagnostic remains.

mod abc;
mod bindings;
mod swf;

use super::{DiffOptions, DiffReport};

pub(super) fn diff_swf_meta(
    old: &crate::Swf,
    new: &crate::Swf,
    opts: &DiffOptions,
    report: &mut DiffReport,
) {
    swf::diff(old, new, opts, report);
}

pub(super) fn diff_bindings(
    old: &crate::Swf,
    new: &crate::Swf,
    id_map: &super::index::IdMap,
    opts: &DiffOptions,
    report: &mut DiffReport,
) {
    bindings::diff(old, new, id_map, opts, report);
}

pub(super) fn diff_abc_meta(
    old: &crate::Swf,
    new: &crate::Swf,
    opts: &DiffOptions,
    report: &mut DiffReport,
) {
    abc::diff(old, new, opts, report);
}
#[cfg(test)]
mod tests {
    use crate::abc::{
        Abc, Class, Constants, Instance, MethodBody, MethodInfo, Multiname, Namespace, Script,
        Trait, TraitData,
    };
    use crate::diff::{
        diff_swfs, write_unified, AbcMetaChange, BindingChange, BindingKind, DiffKind, DiffOptions,
        RenderOptions,
    };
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

    fn binary(id: u16, data: &[u8]) -> Tag {
        let mut body = id.to_le_bytes().to_vec();
        body.extend([0; 4]);
        body.extend_from_slice(data);
        Tag::new(code::DEFINE_BINARY_DATA, body)
    }

    fn symbol_class(entries: &[(u16, &str)]) -> Tag {
        let mut body = (entries.len() as u16).to_le_bytes().to_vec();
        for &(id, name) in entries {
            body.extend(id.to_le_bytes());
            body.extend_from_slice(name.as_bytes());
            body.push(0);
        }
        Tag::new(code::SYMBOL_CLASS, body)
    }

    fn export_assets(entries: &[(u16, &str)]) -> Tag {
        let mut body = (entries.len() as u16).to_le_bytes().to_vec();
        for &(id, name) in entries {
            body.extend(id.to_le_bytes());
            body.extend_from_slice(name.as_bytes());
            body.push(0);
        }
        Tag::new(code::EXPORT_ASSETS, body)
    }

    fn do_abc(abc: &[u8]) -> Tag {
        Tag::new(code::DO_ABC, abc.to_vec())
    }

    fn do_abc2(flags: u32, name: &str, abc: &[u8]) -> Tag {
        let mut body = flags.to_le_bytes().to_vec();
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(abc);
        Tag::new(code::DO_ABC2, body)
    }

    fn simple_abc(class_name: &str) -> Vec<u8> {
        let mut abc = Abc {
            minor: 16,
            major: 46,
            constants: Constants {
                strings: vec![String::new(), class_name.to_string(), String::new()],
                namespaces: vec![
                    Namespace { kind: 0, name: 0 },
                    Namespace {
                        kind: 0x16,
                        name: 2,
                    },
                ],
                ns_sets: vec![vec![]],
                multinames: vec![
                    Multiname::QName {
                        attr: false,
                        ns: 1,
                        name: 1,
                    },
                    Multiname::QName {
                        attr: false,
                        ns: 1,
                        name: 1,
                    },
                ],
                ..Default::default()
            },
            methods: vec![
                MethodInfo {
                    param_types: vec![],
                    return_type: 0,
                    name: 0,
                    flags: 0,
                    optional: vec![],
                    param_names: vec![],
                },
                MethodInfo {
                    param_types: vec![],
                    return_type: 0,
                    name: 0,
                    flags: 0,
                    optional: vec![],
                    param_names: vec![],
                },
                MethodInfo {
                    param_types: vec![],
                    return_type: 0,
                    name: 0,
                    flags: 0,
                    optional: vec![],
                    param_names: vec![],
                },
            ],
            metadata: vec![],
            instances: vec![Instance {
                name: 1,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![],
                iinit: 0,
                traits: vec![],
            }],
            classes: vec![Class {
                cinit: 1,
                traits: vec![],
            }],
            scripts: vec![Script {
                init: 2,
                traits: vec![Trait {
                    name: 1,
                    attrs: 0,
                    data: TraitData::Class {
                        slot_id: 1,
                        class: 0,
                    },
                    metadata: vec![],
                }],
            }],
            bodies: vec![
                MethodBody {
                    method: 0,
                    max_stack: 1,
                    max_regs: 1,
                    init_scope_depth: 0,
                    max_scope_depth: 1,
                    code: vec![0x47],
                    exceptions: vec![],
                    traits: vec![],
                },
                MethodBody {
                    method: 1,
                    max_stack: 1,
                    max_regs: 1,
                    init_scope_depth: 0,
                    max_scope_depth: 1,
                    code: vec![0x47],
                    exceptions: vec![],
                    traits: vec![],
                },
                MethodBody {
                    method: 2,
                    max_stack: 1,
                    max_regs: 1,
                    init_scope_depth: 0,
                    max_scope_depth: 1,
                    code: vec![0x47],
                    exceptions: vec![],
                    traits: vec![],
                },
            ],
            body_of: vec![Some(0), Some(1), Some(2)],
        };
        let _ = &mut abc;
        abc.to_bytes()
    }

    #[test]
    fn swf_meta_diffs_control_and_metadata_tags() {
        let old = make_swf(vec![
            Tag::new(code::FILE_ATTRIBUTES, 0x08u32.to_le_bytes().to_vec()),
            Tag::new(code::SCRIPT_LIMITS, [100, 0, 15, 0].to_vec()),
            Tag::new(code::METADATA, b"<rdf>a\r\nb</rdf>\0".to_vec()),
            Tag::new(code::SET_BACKGROUND_COLOR, vec![0x11, 0x22, 0x33]),
        ]);
        let new = make_swf(vec![
            Tag::new(code::FILE_ATTRIBUTES, 0x09u32.to_le_bytes().to_vec()),
            Tag::new(code::SCRIPT_LIMITS, [200, 0, 15, 0].to_vec()),
            Tag::new(code::METADATA, b"<rdf>a\nb</rdf>\0".to_vec()),
            Tag::new(code::SET_BACKGROUND_COLOR, vec![0x44, 0x55, 0x66]),
        ]);
        let opts = DiffOptions {
            kinds: [DiffKind::Swf].into(),
            ..Default::default()
        };
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert_eq!(report.swf.len(), 3, "{report:#?}");
        assert!(report
            .swf
            .iter()
            .any(|f| f.field == "file_attributes.use_network"
                && f.old == "false"
                && f.new == "true"));
        assert!(report
            .swf
            .iter()
            .any(|f| f.field == "script_limits.max_recursion_depth"
                && f.old == "100"
                && f.new == "200"));
        assert!(report
            .swf
            .iter()
            .any(|f| f.field == "background_color" && f.old == "#112233" && f.new == "#445566"));
        // Normalized CRLF -> LF in Metadata means no metadata diff.
        assert!(!report.swf.iter().any(|f| f.field == "metadata"));
        assert_eq!(report.summary.modified, 3);

        let mut text = Vec::new();
        write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("[swf]"), "{text}");
    }

    #[test]
    fn bindings_diff_suppresses_non_semantic_id_shift_and_tracks_docclass() {
        let old = make_swf(vec![
            binary(7, b"same"),
            symbol_class(&[(0, "OldMain"), (7, "assets.Item")]),
            export_assets(&[(7, "item_export")]),
        ]);
        let new = make_swf(vec![
            binary(8, b"same"),
            symbol_class(&[(0, "NewMain"), (8, "assets.Item")]),
            export_assets(&[(8, "item_export")]),
        ]);
        let opts = DiffOptions {
            kinds: [DiffKind::Bindings].into(),
            ..Default::default()
        };
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert_eq!(report.bindings.len(), 2, "{report:#?}");
        assert!(report
            .bindings
            .iter()
            .any(|b| b.kind == BindingKind::DocumentClass
                && b.name == "OldMain"
                && matches!(b.change, BindingChange::Removed { .. })));
        assert!(report
            .bindings
            .iter()
            .any(|b| b.kind == BindingKind::DocumentClass
                && b.name == "NewMain"
                && matches!(b.change, BindingChange::Added { .. })));
        assert_eq!(
            (
                report.summary.added,
                report.summary.removed,
                report.summary.modified
            ),
            (1, 1, 0)
        );

        // With show_non_semantic, the 7 -> 8 shift surfaces on both SymbolClass and ExportAsset.
        let shown = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                kinds: [DiffKind::Bindings].into(),
                show_non_semantic: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(shown.bindings.len(), 4, "{shown:#?}");
        assert_eq!(shown.summary.modified, 2);
    }

    #[test]
    fn symbol_class_follows_the_exported_asset_across_an_id_swap() {
        let file = |a, b, target| make_swf(vec![
            binary(a, b"a"),
            binary(b, b"b"),
            export_assets(&[(a, "A"), (b, "B")]),
            symbol_class(&[(target, "Logo")]),
        ]);
        let opts = DiffOptions { kinds: [DiffKind::Bindings].into(), ..Default::default() };
        let old = file(5, 6, 5);
        let moved = file(6, 5, 6);
        let rebound = file(6, 5, 5);
        assert!(!diff_swfs(&old, &moved, &opts).unwrap().has_differences());
        for (a, b) in [(&old, &rebound), (&rebound, &old)] {
            let report = diff_swfs(a, b, &opts).unwrap();
            assert_eq!(report.summary.modified, 1, "{report:#?}");
            assert_eq!(report.bindings.len(), 1);
            assert_eq!(report.bindings[0].name, "Logo");
            let BindingChange::Modified { old_target, new_target } = &report.bindings[0].change else {
                panic!("{report:#?}");
            };
            assert_ne!(old_target, new_target);
        }
    }

    #[test]
    fn abc_meta_detects_flags_entry_point_and_lossy_strings() {
        let mut abc1 = simple_abc("MainA");
        let mut abc2 = simple_abc("MainB");
        // Both valid, different flags and entry point.
        let old = make_swf(vec![do_abc2(1, "frame1", &abc1)]);
        let new = make_swf(vec![do_abc2(0, "frame1", &abc2)]);
        let opts = DiffOptions {
            kinds: [DiffKind::Abc].into(),
            ..Default::default()
        };
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert_eq!(report.abc.len(), 1, "{report:#?}");
        let AbcMetaChange::Modified { details } = &report.abc[0].change else {
            panic!("{report:#?}");
        };
        assert!(details
            .iter()
            .any(|d| d.field == "flags" && d.old == "LazyInitialize" && d.new == "none"));
        assert!(details.iter().any(|d| d.field == "entry_point"
            && d.old.contains("MainA")
            && d.new.contains("MainB")));

        // Corrupt ABCs with identical container headers produce zero [abc] diffs, but must still
        // surface an `[incomplete]` diagnostic even when `Scripts` is excluded (`--kinds abc`).
        let broken1 = make_swf(vec![do_abc2(1, "broken", b"\xde\xad\xbe\xef")]);
        let broken2 = make_swf(vec![do_abc2(1, "broken", b"\x00\x01\x02\x03")]);
        let report = diff_swfs(&broken1, &broken2, &opts).unwrap();
        assert!(report.abc.is_empty(), "{report:#?}");
        assert!(!report.is_complete(), "{report:#?}");
        assert!(report.has_differences(), "{report:#?}");
        assert_eq!(report.incomplete.len(), 1, "{report:#?}");
        assert_eq!(report.incomplete[0].side, "both");
        assert_eq!(report.incomplete[0].raw_bytes_differ, Some(true));

        // Invalid-UTF-8 string bytes that decode to the same lossy string still differ via raw hash.
        abc1.clear();
        abc2.clear();
        let make_lossy = |bad: [u8; 2]| -> Vec<u8> {
            let mut d = Vec::new();
            d.extend_from_slice(&16u16.to_le_bytes());
            d.extend_from_slice(&46u16.to_le_bytes());
            d.extend_from_slice(&[1, 1, 1]); // ints, uints, doubles
            d.extend_from_slice(&[2, 2]); // strings count 2, len 2
            d.extend_from_slice(&bad);
            d.extend_from_slice(&[1, 1, 1, 0, 0, 0, 0, 0]); // ns, nsset, mn, method, meta, inst, script, body
            d
        };
        let l1 = make_swf(vec![do_abc2(1, "lossy", &make_lossy([0xff, 0xfe]))]);
        let l2 = make_swf(vec![do_abc2(1, "lossy", &make_lossy([0x80, 0x81]))]);
        let report = diff_swfs(&l1, &l2, &opts).unwrap();
        assert_eq!(report.abc.len(), 1, "{report:#?}");
        let AbcMetaChange::Modified { details } = &report.abc[0].change else {
            panic!("{report:#?}");
        };
        assert!(details
            .iter()
            .any(|d| d.field == "lossy_strings" && d.old != d.new));
    }

    #[test]
    fn check_added_assets_with_bindings() {
        let old = make_swf(vec![]);
        let new = make_swf(vec![
            binary(10, b"exported"),
            export_assets(&[(10, "assets.Exported")]),
            binary(11, b"linked"),
            symbol_class(&[(11, "assets.Linked")]),
        ]);
        let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
        assert_eq!(report.assets.len(), 2, "{report:#?}");
        assert_eq!(report.bindings.len(), 2, "{report:#?}");
        assert_eq!(report.summary.added, 4, "{report:#?}");
    }

    #[test]
    fn unnamed_abc_exact_raw_pairing_keeps_retained_second() {
        let first = simple_abc("Alpha");
        let second = simple_abc("Beta");
        let opts = DiffOptions {
            kinds: [DiffKind::Abc].into(),
            ..Default::default()
        };

        // Deleting the first unnamed container reports exactly that container as removed
        // at its own path; the retained second container stays paired with itself instead
        // of being re-attributed to the removed slot.
        let old = make_swf(vec![do_abc(&first), do_abc(&second)]);
        let new = make_swf(vec![do_abc(&second)]);
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert_eq!(report.abc.len(), 1, "{report:#?}");
        assert!(
            matches!(report.abc[0].change, AbcMetaChange::Removed { .. }),
            "{report:#?}"
        );
        assert_eq!(report.abc[0].location, "[0]", "{report:#?}");
        assert_eq!(
            (
                report.summary.added,
                report.summary.removed,
                report.summary.modified
            ),
            (0, 1, 0),
            "{report:#?}"
        );

        // The mirrored comparison is the insertion-at-front case: the retained second
        // still pairs with itself and the new first is added at its own path.
        let mirrored = diff_swfs(&new, &old, &opts).unwrap();
        assert_eq!(mirrored.abc.len(), 1, "{mirrored:#?}");
        assert!(
            matches!(mirrored.abc[0].change, AbcMetaChange::Added { .. }),
            "{mirrored:#?}"
        );
        assert_eq!(mirrored.abc[0].location, "[0]", "{mirrored:#?}");
        assert_eq!(
            (
                mirrored.summary.added,
                mirrored.summary.removed,
                mirrored.summary.modified
            ),
            (1, 0, 0),
            "{mirrored:#?}"
        );

        // A path filter still sees only the side on which the container actually exists.
        let filtered = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                kinds: [DiffKind::Abc].into(),
                filter: Some("[1]".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(filtered.abc.is_empty(), "{filtered:#?}");

        // Unnamed DoABC2 (empty name) containers follow the same exact-raw rule.
        let old2 = make_swf(vec![do_abc2(0, "", &first), do_abc2(0, "", &second)]);
        let new2 = make_swf(vec![do_abc2(0, "", &second)]);
        let report2 = diff_swfs(&old2, &new2, &opts).unwrap();
        assert_eq!(report2.abc.len(), 1, "{report2:#?}");
        assert!(
            matches!(report2.abc[0].change, AbcMetaChange::Removed { .. }),
            "{report2:#?}"
        );
        assert_eq!(report2.abc[0].location, "[0]", "{report2:#?}");
    }

    #[test]
    fn rdf_metadata_diffs_one_field_per_changed_leaf() {
        let doc = |date: &str, creator: &str| {
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n  <rdf:Description rdf:about=\"\">\n    <dc:date>{date}</dc:date>\n    <dc:creator>{creator}</dc:creator>\n  </rdf:Description>\n</rdf:RDF>\0"
            )
            .into_bytes()
        };
        let old = make_swf(vec![Tag::new(code::METADATA, doc("2024-6-21", "tool-a"))]);
        let new = make_swf(vec![Tag::new(code::METADATA, doc("2026-10-30", "tool-a"))]);
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                kinds: [DiffKind::Swf].into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.swf.len(), 1, "{report:#?}");
        assert_eq!(report.swf[0].field, "metadata.dc:date", "{report:#?}");
        assert_eq!(
            (report.swf[0].old.as_str(), report.swf[0].new.as_str()),
            ("2024-6-21", "2026-10-30")
        );
    }

    #[test]
    fn rdf_metadata_keeps_the_raw_field_when_the_element_tree_differs() {
        let doc = |date: &str, extra: &str| {
            format!(
                "<rdf:RDF><rdf:Description><dc:date>{date}</dc:date>{extra}</rdf:Description></rdf:RDF>\0"
            )
            .into_bytes()
        };
        let old = make_swf(vec![Tag::new(code::METADATA, doc("2024-6-21", ""))]);
        let new = make_swf(vec![Tag::new(
            code::METADATA,
            doc("2024-6-21", "<dc:creator>tool-b</dc:creator>"),
        )]);
        let report = diff_swfs(
            &old,
            &new,
            &DiffOptions {
                kinds: [DiffKind::Swf].into(),
                ..Default::default()
            },
        )
        .unwrap();
        // One side has an element the other does not: the whole document stays the field, so the
        // added element cannot vanish from the report.
        assert_eq!(report.swf.len(), 1, "{report:#?}");
        assert_eq!(report.swf[0].field, "metadata", "{report:#?}");
        assert!(report.swf[0].new.contains("dc:creator"), "{report:#?}");
    }

    #[test]
    fn r01_dangling_and_recovered_bindings_report_modified_while_sync_renumber_stays_silent() {
        let old = make_swf(vec![
            binary(5, b"logo-bytes"),
            export_assets(&[(5, "LogoData")]),
            symbol_class(&[(5, "Logo")]),
        ]);
        let dangling = make_swf(vec![
            binary(6, b"logo-bytes"),
            export_assets(&[(6, "LogoData")]),
            symbol_class(&[(5, "Logo")]),
        ]);
        let synced = make_swf(vec![
            binary(6, b"logo-bytes"),
            export_assets(&[(6, "LogoData")]),
            symbol_class(&[(6, "Logo")]),
        ]);

        for opts in [
            DiffOptions::default(),
            DiffOptions { kinds: [DiffKind::Bindings].into(), ..Default::default() },
        ] {
            // Forward (resolved -> dangling) and reverse (dangling -> resolved) must both report Modified.
            for (a, b) in [(&old, &dangling), (&dangling, &old)] {
                let report = diff_swfs(a, b, &opts).unwrap();
                assert!(report.has_differences(), "{report:#?}");
                let logo = report
                    .bindings
                    .iter()
                    .find(|binding| binding.kind == BindingKind::SymbolClass && binding.name == "Logo")
                    .unwrap_or_else(|| panic!("expected Logo binding diff: {report:#?}"));
                let BindingChange::Modified { old_target, new_target } = &logo.change else {
                    panic!("expected Modified for dangling/recovery: {report:#?}");
                };
                assert_ne!(old_target, new_target, "{report:#?}");
                assert!(
                    old_target.contains("unresolved") ^ new_target.contains("unresolved"),
                    "exactly one side should be marked unresolved: {report:#?}"
                );
            }
            // Control: synchronized renumbering stays silent in semantic mode.
            let sync_report = diff_swfs(&old, &synced, &opts).unwrap();
            assert!(!sync_report.has_differences(), "{sync_report:#?}");
            assert!(sync_report.bindings.is_empty(), "{sync_report:#?}");
            assert!(
                sync_report.summary.non_semantic_suppressed >= 2,
                "expected suppressed binding shifts to be counted: {sync_report:#?}"
            );
        }
    }

    #[test]
    fn r07_abc_only_mode_reports_incomplete_without_duplicating_in_full_mode() {
        let valid = make_swf(vec![do_abc2(1, "same_header", &simple_abc("Healthy"))]);
        let corrupt_a = make_swf(vec![do_abc2(1, "same_header", b"\xde\xad\xbe\xef")]);
        let corrupt_b = make_swf(vec![do_abc2(1, "same_header", b"\x00\x01\x02\x03")]);
        let abc_only = DiffOptions {
            kinds: [DiffKind::Abc].into(),
            ..Default::default()
        };

        // Both corrupt (forward & reverse).
        for (a, b) in [(&corrupt_a, &corrupt_b), (&corrupt_b, &corrupt_a)] {
            let report = diff_swfs(a, b, &abc_only).unwrap();
            assert!(!report.is_complete(), "{report:#?}");
            assert!(report.has_differences(), "{report:#?}");
            assert_eq!(report.incomplete.len(), 1, "{report:#?}");
            assert_eq!(report.incomplete[0].side, "both");
            assert_eq!(report.incomplete[0].raw_bytes_differ, Some(true));
        }

        // Identical corrupt bytes: incomplete with raw_bytes_differ = Some(false).
        let same_corrupt = diff_swfs(&corrupt_a, &corrupt_a, &abc_only).unwrap();
        assert!(!same_corrupt.is_complete(), "{same_corrupt:#?}");
        assert!(!same_corrupt.has_differences(), "{same_corrupt:#?}");
        assert_eq!(same_corrupt.incomplete.len(), 1, "{same_corrupt:#?}");
        assert_eq!(same_corrupt.incomplete[0].raw_bytes_differ, Some(false));

        // One corrupt + one valid (forward & reverse).
        let old_bad = diff_swfs(&corrupt_a, &valid, &abc_only).unwrap();
        assert!(!old_bad.is_complete(), "{old_bad:#?}");
        assert!(old_bad.has_differences(), "{old_bad:#?}");
        assert_eq!(old_bad.incomplete.len(), 1, "{old_bad:#?}");
        assert_eq!(old_bad.incomplete[0].side, "old");
        assert_eq!(old_bad.incomplete[0].raw_bytes_differ, None);

        let new_bad = diff_swfs(&valid, &corrupt_a, &abc_only).unwrap();
        assert!(!new_bad.is_complete(), "{new_bad:#?}");
        assert!(new_bad.has_differences(), "{new_bad:#?}");
        assert_eq!(new_bad.incomplete.len(), 1, "{new_bad:#?}");
        assert_eq!(new_bad.incomplete[0].side, "new");
        assert_eq!(new_bad.incomplete[0].raw_bytes_differ, None);

        // Full default mode (Abc + Scripts) must NOT duplicate incomplete entries.
        let full = diff_swfs(&corrupt_a, &corrupt_b, &DiffOptions::default()).unwrap();
        assert_eq!(full.incomplete.len(), 1, "no duplicate incomplete entries: {full:#?}");
        assert_eq!(full.incomplete[0].side, "both");
        assert_eq!(full.incomplete[0].raw_bytes_differ, Some(true));
    }

    #[test]
    fn filter_does_not_hide_incomplete_corrupt_abc() {
        let corrupt = make_swf(vec![do_abc2(1, "broken", b"\xde\xad\xbe\xef")]);
        for kinds in [
            [DiffKind::Abc].into(),
            [DiffKind::Abc, DiffKind::Export(crate::export::Kind::Scripts)].into(),
        ] {
            let report = diff_swfs(
                &corrupt,
                &corrupt,
                &DiffOptions {
                    kinds,
                    filter: Some("no.such.Script".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(!report.is_complete(), "filter must not hide incomplete ABC: {report:#?}");
            assert_eq!(report.incomplete.len(), 1, "{report:#?}");
            assert!(report.abc.is_empty(), "{report:#?}");
            assert!(!report.has_differences(), "{report:#?}");
        }
    }

    #[test]
    fn swf_string_tags_distinguish_invalid_utf8_and_post_nul_trailing_bytes() {
        let opts = DiffOptions {
            kinds: [DiffKind::Swf].into(),
            ..Default::default()
        };
        // Distinct invalid UTF-8 bytes that both decode to U+FFFD must still differ.
        let old_utf8 = make_swf(vec![Tag::new(code::METADATA, vec![0xff, 0xfe, 0])]);
        let new_utf8 = make_swf(vec![Tag::new(code::METADATA, vec![0x80, 0x81, 0])]);
        let report_utf8 = diff_swfs(&old_utf8, &new_utf8, &opts).unwrap();
        assert!(report_utf8.has_differences(), "{report_utf8:#?}");
        assert!(
            report_utf8.swf.iter().any(|f| f.field == "metadata.raw_hash" && f.old != f.new),
            "{report_utf8:#?}"
        );

        // Trailing bytes after the NUL terminator must not be ignored.
        let old_trail = make_swf(vec![Tag::new(code::METADATA, b"ok\0trailA".to_vec())]);
        let new_trail = make_swf(vec![Tag::new(code::METADATA, b"ok\0trailB".to_vec())]);
        let report_trail = diff_swfs(&old_trail, &new_trail, &opts).unwrap();
        assert!(report_trail.has_differences(), "{report_trail:#?}");
        assert!(
            report_trail
                .swf
                .iter()
                .any(|f| f.field == "metadata.trailing_bytes" && f.old != f.new),
            "{report_trail:#?}"
        );
    }

    #[test]
    fn import_assets_encoding_prevents_delimiter_collision_and_shows_ids_when_expanded() {
        let import_tag = |entries: &[(u16, &str)]| {
            let mut body = b"lib.swf\0".to_vec();
            body.extend([1, 0]);
            body.extend((entries.len() as u16).to_le_bytes());
            for &(id, name) in entries {
                body.extend(id.to_le_bytes());
                body.extend_from_slice(name.as_bytes());
                body.push(0);
            }
            Tag::new(code::IMPORT_ASSETS2, body)
        };
        let two = make_swf(vec![import_tag(&[(5, "A"), (6, "B")])]);
        let one_comma = make_swf(vec![import_tag(&[(5, "A, B")])]);
        let opts = DiffOptions {
            kinds: [DiffKind::Swf].into(),
            ..Default::default()
        };
        let collision_report = diff_swfs(&two, &one_comma, &opts).unwrap();
        assert!(collision_report.has_differences(), "{collision_report:#?}");
        assert!(
            collision_report.swf.iter().any(|f| f.field == "import_assets.symbols"),
            "{collision_report:#?}"
        );

        // Pure ID shift is silent in semantic mode and visible in expanded mode.
        let shifted = make_swf(vec![import_tag(&[(15, "A"), (16, "B")])]);
        let semantic = diff_swfs(&two, &shifted, &opts).unwrap();
        assert!(!semantic.has_differences(), "{semantic:#?}");

        let expanded = diff_swfs(
            &two,
            &shifted,
            &DiffOptions {
                kinds: [DiffKind::Swf].into(),
                show_non_semantic: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(expanded.has_differences(), "{expanded:#?}");
        let sym = expanded
            .swf
            .iter()
            .find(|f| f.field == "import_assets.symbols")
            .unwrap_or_else(|| panic!("{expanded:#?}"));
        assert!(sym.old.contains("id:5") && sym.new.contains("id:15"), "{expanded:#?}");
    }

    #[test]
    fn bindings_suppression_increments_non_semantic_suppressed_consistently() {
        let old = make_swf(vec![
            binary(7, b"same"),
            symbol_class(&[(7, "assets.Item")]),
            export_assets(&[(7, "item_export")]),
        ]);
        let new = make_swf(vec![
            binary(8, b"same"),
            symbol_class(&[(8, "assets.Item")]),
            export_assets(&[(8, "item_export")]),
        ]);

        // Bindings-only: 2 suppressed binding shifts (SymbolClass + ExportAsset).
        let bindings_only = diff_swfs(
            &old,
            &new,
            &DiffOptions { kinds: [DiffKind::Bindings].into(), ..Default::default() },
        )
        .unwrap();
        assert!(!bindings_only.has_differences(), "{bindings_only:#?}");
        assert_eq!(bindings_only.summary.non_semantic_suppressed, 2, "{bindings_only:#?}");

        // Full default run: 1 suppressed asset shift + 2 suppressed binding shifts = 3.
        let full = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
        assert!(!full.has_differences(), "{full:#?}");
        assert_eq!(full.summary.non_semantic_suppressed, 3, "{full:#?}");
    }
}
