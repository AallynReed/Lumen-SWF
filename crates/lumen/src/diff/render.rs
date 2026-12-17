//! Report formatters in [`readable`] and [`git`] share the plain-text helpers and cleanup.

mod common;
mod git;
mod readable;
mod style;
mod text;

pub(super) use git::format_git;
pub(super) use readable::{format_json, format_stat, format_unified};

#[cfg(test)]
mod tests {
    use super::common::{footer_tip, inspect_command, trivial_initializer};
    use super::readable::{format_stat, format_unified};
    use super::style::{short_hash, shorten_blake3};
    use super::text::readable_line;
    use crate::diff::{
        CodeViewDiff, CodeViewKind, DiffLine, DiffReport, FallbackReason, FieldChange,
        RenderOptions, ReportMode, ScriptChange, ScriptDiff, ScriptIncomplete, ScriptLanguage,
        SemanticVerdict, TextHunk, UnitDiff,
    };

    fn script(structure: Vec<FieldChange>, units: Vec<UnitDiff>) -> ScriptDiff {
        ScriptDiff {
            key: "demo.Example".into(),
            language: ScriptLanguage::As3,
            change: ScriptChange::Modified { structure, units },
            frame_event_shifts: Vec::new(),
        }
    }

    fn modified_unit(name: &str) -> UnitDiff {
        UnitDiff {
            name: name.into(),
            verdict: SemanticVerdict::Changed {
                signature: false,
                metadata: false,
                body: true,
            },
            views: Vec::new(),
        }
    }

    #[test]
    fn qnames_collapse_to_the_name_action_script_writes() {
        assert_eq!(
            readable_line("QName(PackageNamespace(\"\"),\"Foo\")"),
            "Foo"
        );
        assert_eq!(
            readable_line("QName(PackageNamespace(\"a.b\"),\"Foo\")"),
            "a.b.Foo"
        );
        assert_eq!(
            readable_line("QName(PrivateNamespace(null,\"4\"),\"_x\")"),
            "private _x"
        );
        assert_eq!(
            readable_line("QName(ProtectedNamespace(\"pkg:Cls\"),\"x\")"),
            "protected x"
        );
        // A namespace shape the renderer cannot turn into an identifier keeps the descriptor.
        assert_eq!(
            readable_line("QName(ExplicitNamespace(\"x\"),\"y\")"),
            "QName(ExplicitNamespace(\"x\"),\"y\")"
        );
        assert_eq!(readable_line("ProtectedNamespace(\"pkg:Cls\")"), "pkg:Cls");
    }

    #[test]
    fn a_default_signature_loses_the_descriptor_noise_but_keeps_real_flags() {
        assert_eq!(
            readable_line("signature method [attributes 0] () -> QName(PackageNamespace(\"\"),\"void\") [flags 00]"),
            "signature () -> void"
        );
        assert_eq!(
            readable_line(
                "signature method [attributes 0] (a: QName(PackageNamespace(\"\"),\"int\")) -> QName(PackageNamespace(\"\"),\"void\") [flags 0b]"
            ),
            "signature (a: int) -> void [flags 0b]"
        );
    }

    #[test]
    fn a_trait_field_drops_the_owner_it_already_names() {
        // The field name carries the trait, so the repeated `QName(...)` in front of the value goes.
        assert_eq!(
            readable_line(
                "trait run (method): QName(PackageNamespace(\"demo\"),\"run\") method [attributes 0] () -> QName(PackageNamespace(\"\"),\"void\") [flags 00]"
            ),
            "trait run (method): method () -> void"
        );
        // A descriptor naming some other trait is a real value, not a repetition.
        assert_eq!(
            readable_line(
                "trait run (method): QName(PackageNamespace(\"demo\"),\"other\") [flags 00]"
            ),
            "trait run (method): demo.other"
        );
    }

    #[test]
    fn an_as2_source_line_is_left_alone() {
        assert_eq!(readable_line("trace(\"a: b\");"), "trace(\"a: b\");");
        assert_eq!(readable_line("var count: int = 3;"), "var count: int = 3;");
    }

    #[test]
    fn as2_source_keeps_descriptor_like_literals_in_semantic_mode() {
        let literal =
            "trace('x [flags 00] [attributes 0] QName(PackageNamespace(\"demo\"),\"run\")');";
        let report = DiffReport {
            mode: ReportMode::Semantic,
            scripts: vec![
                ScriptDiff {
                    key: "frame_1".into(),
                    language: ScriptLanguage::As2,
                    change: ScriptChange::Added {
                        hunks: vec![TextHunk {
                            old_start: 0,
                            old_lines: 0,
                            new_start: 1,
                            new_lines: 1,
                            header_note: None,
                            lines: vec![DiffLine::Insert(literal.into())],
                        }],
                    },
                    frame_event_shifts: Vec::new(),
                },
                script(
                    vec![FieldChange {
                        field: "trait run (method)".into(),
                        old: "QName(PackageNamespace(\"demo\"),\"run\") method [attributes 0] () -> QName(PackageNamespace(\"\"),\"void\") [flags 00]".into(),
                        new: "QName(PackageNamespace(\"demo\"),\"run\") method [attributes 0] () -> QName(PackageNamespace(\"\"),\"int\") [flags 00]".into(),
                    }],
                    Vec::new(),
                ),
            ],
            ..DiffReport::default()
        };
        let mut text = Vec::new();
        format_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        // AS2 is verbatim source: the literal survives byte for byte in semantic mode.
        assert!(text.contains(&format!("+{literal}")), "{text}");
        // AS3 still goes through the descriptor cleanup.
        assert!(
            text.contains("+ trait run (method): method () -> int"),
            "{text}"
        );
    }

    #[test]
    fn a_bare_initializer_hunk_is_trivial_and_a_real_one_is_not() {
        let hunk = |note: &str, line: &str| TextHunk {
            old_start: 0,
            old_lines: 0,
            new_start: 1,
            new_lines: 1,
            header_note: Some(note.to_owned()),
            lines: vec![DiffLine::Insert(line.to_owned())],
        };
        assert!(trivial_initializer(&hunk(
            "class initializer [as]",
            "signature () -> * [flags 00]"
        )));
        assert!(!trivial_initializer(&hunk(
            "class initializer [as]",
            "signature () -> void [flags 00]"
        )));
        assert!(!trivial_initializer(&hunk(
            "structure",
            "signature () -> * [flags 00]"
        )));
    }

    #[test]
    fn digests_are_shortened_to_twelve_hex_digits() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(short_hash(hash), "0123456789ab");
        assert_eq!(short_hash("short"), "short");
        assert_eq!(
            shorten_blake3(&format!("frames:root (12 codes, blake3 {hash})")),
            "frames:root (12 codes, blake3 0123456789ab)"
        );
    }

    #[test]
    fn the_closing_hint_names_the_inputs_and_the_new_side_only_when_it_differs() {
        let report = DiffReport {
            scripts: vec![script(Vec::new(), vec![modified_unit("static run")])],
            ..DiffReport::default()
        };
        // The default options print placeholder inputs and no new-side command.
        let plain = footer_tip(&report, &RenderOptions::default()).unwrap();
        assert_eq!(
            plain,
            "# Tip: inspect bytecode with: lumen-swf-cli pcode OLD.swf demo.Example --method 'static run'"
        );
        let labeled = footer_tip(
            &report,
            &RenderOptions {
                old_label: Some("old.swf".into()),
                new_label: Some("new.swf".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            labeled,
            "# Tip: inspect bytecode with: lumen-swf-cli pcode old.swf demo.Example --method 'static run' (new side: lumen-swf-cli pcode new.swf demo.Example --method 'static run')"
        );
        // A script with no unit has nothing to name: no hint rather than a misleading one.
        let empty = DiffReport {
            scripts: vec![script(Vec::new(), Vec::new())],
            ..DiffReport::default()
        };
        assert!(footer_tip(&empty, &RenderOptions::default()).is_none());
    }

    #[test]
    fn the_per_unit_hint_uses_the_caller_labels_and_quotes_paths() {
        // A unit that fell back to p-code is the only one that prints its own hint.
        let mut unit = modified_unit("static run");
        unit.views.push(CodeViewDiff {
            kind: CodeViewKind::NormalizedPcode,
            fallback: Some(FallbackReason::OldDegraded),
            pcode_similarity_bps: None,
            hunks: Vec::new(),
        });
        let report = DiffReport {
            scripts: vec![script(Vec::new(), vec![unit])],
            ..DiffReport::default()
        };

        let render = |opts: &RenderOptions| {
            let mut text = Vec::new();
            format_unified(&report, &mut text, opts).unwrap();
            String::from_utf8(text).unwrap()
        };
        let plain = render(&RenderOptions::default());
        assert!(
            plain.contains("    # inspect: lumen-swf-cli pcode OLD.swf demo.Example --method 'static run'"),
            "the placeholder label is the default: {plain}"
        );

        // A real path label replaces the placeholder, exactly as the footer tip already does.
        let labeled = render(&RenderOptions {
            old_label: Some("old.swf".into()),
            ..Default::default()
        });
        assert!(
            labeled.contains("    # inspect: lumen-swf-cli pcode old.swf demo.Example --method 'static run'"),
            "the per-unit hint must read the caller label: {labeled}"
        );
        assert!(
            !labeled.contains("OLD.swf"),
            "no placeholder may survive a real label: {labeled}"
        );
        // A unit that printed its own hint suppresses the section footer: one command is enough.
        assert!(
            !labeled.contains("# Tip:"),
            "the per-unit hint replaces the footer: {labeled}"
        );
    }

    #[test]
    fn inspect_commands_quote_paths_that_need_shell_quoting() {
        // Plain arguments stay unquoted; spaces, quotes, and shell metacharacters are single-quoted.
        assert_eq!(
            inspect_command("old.swf", "demo.Example", "static run"),
            "lumen-swf-cli pcode old.swf demo.Example --method 'static run'"
        );
        assert_eq!(
            inspect_command("C:\\Program Files\\old.swf", "demo.Example", "static run"),
            "lumen-swf-cli pcode 'C:\\Program Files\\old.swf' demo.Example --method 'static run'"
        );
        // A path already holding a double quote cannot be double-quoted without rewriting it.
        assert_eq!(
            inspect_command("weird\"name.swf", "demo.Example", "static run"),
            "lumen-swf-cli pcode 'weird\"name.swf' demo.Example --method 'static run'"
        );
        assert_eq!(
            inspect_command("dir with/it's.swf", "demo.Example", "static run"),
            "lumen-swf-cli pcode 'dir with/it'\\''s.swf' demo.Example --method 'static run'"
        );
        // A supplied shell-special character is quoted, never left to be expanded.
        assert_eq!(
            inspect_command("$HOME/a&b;c.swf", "demo.Example", "static run"),
            "lumen-swf-cli pcode '$HOME/a&b;c.swf' demo.Example --method 'static run'"
        );
    }

    #[test]
    fn inspect_commands_quote_all_args_and_insert_option_boundary() {
        // Class and method names with `$`, quotes, or spaces must be single-quoted so shells
        // cannot expand variables or break quoting.
        assert_eq!(
            inspect_command("old.swf", "pkg.Foo$1", "run$it \"now\" 'here'"),
            "lumen-swf-cli pcode old.swf 'pkg.Foo$1' --method 'run$it \"now\" '\\''here'\\'''"
        );
        // Leading `-` on positional arguments inserts `--` after `--method`, and leading `-` on
        // the method uses `--method=...` so clap never mistakes it for a flag.
        assert_eq!(
            inspect_command("-old.swf", "demo.Example", "run"),
            "lumen-swf-cli pcode --method run -- -old.swf demo.Example"
        );
        assert_eq!(
            inspect_command("old.swf", "-Example", "-run $x"),
            "lumen-swf-cli pcode --method='-run $x' -- old.swf -Example"
        );
        // Empty arguments stay visible as empty shell tokens.
        assert_eq!(
            inspect_command("", "demo.Example", "run"),
            "lumen-swf-cli pcode '' demo.Example --method run"
        );
    }

    #[test]
    fn a_pcode_report_keeps_the_raw_descriptors_in_its_script_text() {
        let structure = FieldChange {
            field: "trait run (method)".into(),
            old: "QName(PackageNamespace(\"demo\"),\"run\") method [attributes 0] () -> QName(PackageNamespace(\"\"),\"void\") [flags 00]".into(),
            new: "QName(PackageNamespace(\"demo\"),\"run\") method [attributes 0] () -> QName(PackageNamespace(\"\"),\"int\") [flags 00]".into(),
        };
        let render = |mode| {
            let report = DiffReport {
                mode,
                scripts: vec![script(vec![structure.clone()], Vec::new())],
                ..DiffReport::default()
            };
            let mut text = Vec::new();
            format_unified(&report, &mut text, &RenderOptions::default()).unwrap();
            String::from_utf8(text).unwrap()
        };
        let semantic = render(ReportMode::Semantic);
        assert!(
            semantic.contains("+ trait run (method): method () -> int"),
            "{semantic}"
        );
        let pcode = render(ReportMode::Pcode);
        assert!(
            pcode.contains("QName(PackageNamespace(\"demo\"),\"run\")"),
            "{pcode}"
        );
        assert!(!pcode.contains("trait run (method): method"), "{pcode}");
    }

    #[test]
    fn output_is_always_plain_text() {
        // The renderer never emits ANSI escapes: a pipe, a file, or a diff tool reading the
        // output always gets the exact bytes.
        let report = DiffReport {
            scripts: vec![script(Vec::new(), vec![modified_unit("static run")])],
            ..DiffReport::default()
        };
        let mut text = Vec::new();
        format_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(!text.contains('\u{1b}'), "{text:?}");
    }

    fn renamed_script(units: Vec<UnitDiff>) -> ScriptDiff {
        ScriptDiff {
            key: "demo.NewName".into(),
            language: ScriptLanguage::As3,
            change: ScriptChange::Renamed {
                old_key: "demo.OldName".into(),
                new_key: "demo.NewName".into(),
                similarity_bps: 9_900,
                structure: Vec::new(),
                units,
            },
            frame_event_shifts: Vec::new(),
        }
    }

    fn labels() -> RenderOptions {
        RenderOptions {
            old_label: Some("old.swf".into()),
            new_label: Some("new.swf".into()),
            ..Default::default()
        }
    }

    #[test]
    fn the_footer_hint_prefers_a_method_present_on_both_sides() {
        // An added-only unit cannot be named in the old input, so the footer must not pick it
        // when a method that exists on both sides is available.
        let report = DiffReport {
            scripts: vec![script(
                Vec::new(),
                vec![
                    UnitDiff {
                        name: "static added".into(),
                        verdict: SemanticVerdict::Added,
                        views: Vec::new(),
                    },
                    modified_unit("static run"),
                ],
            )],
            ..DiffReport::default()
        };
        let tip = footer_tip(&report, &labels()).unwrap();
        assert_eq!(
            tip,
            "# Tip: inspect bytecode with: lumen-swf-cli pcode old.swf demo.Example --method 'static run' (new side: lumen-swf-cli pcode new.swf demo.Example --method 'static run')"
        );
    }

    #[test]
    fn an_added_only_method_names_the_new_input_only() {
        let report = DiffReport {
            scripts: vec![script(
                Vec::new(),
                vec![UnitDiff {
                    name: "static added".into(),
                    verdict: SemanticVerdict::Added,
                    views: Vec::new(),
                }],
            )],
            ..DiffReport::default()
        };
        let tip = footer_tip(&report, &labels()).unwrap();
        assert_eq!(
            tip,
            "# Tip: inspect bytecode with: lumen-swf-cli pcode new.swf demo.Example --method 'static added'"
        );
        assert!(!tip.contains("old.swf"), "{tip}");
    }

    #[test]
    fn a_removed_only_method_names_the_old_input_only() {
        let report = DiffReport {
            scripts: vec![script(
                Vec::new(),
                vec![UnitDiff {
                    name: "static gone".into(),
                    verdict: SemanticVerdict::Removed,
                    views: Vec::new(),
                }],
            )],
            ..DiffReport::default()
        };
        let tip = footer_tip(&report, &labels()).unwrap();
        assert_eq!(
            tip,
            "# Tip: inspect bytecode with: lumen-swf-cli pcode old.swf demo.Example --method 'static gone'"
        );
        assert!(
            !tip.contains("new.swf") && !tip.contains("new side"),
            "{tip}"
        );
    }

    #[test]
    fn a_renamed_script_names_each_side_by_its_own_class_key() {
        let method = footer_tip(
            &DiffReport {
                scripts: vec![renamed_script(vec![modified_unit("static run")])],
                ..DiffReport::default()
            },
            &labels(),
        )
        .unwrap();
        assert!(
            method.contains("lumen-swf-cli pcode old.swf demo.OldName --method 'static run'"),
            "{method}"
        );
        assert!(
            method.contains(
                "(new side: lumen-swf-cli pcode new.swf demo.NewName --method 'static run')"
            ),
            "{method}"
        );

        let initializer = footer_tip(
            &DiffReport {
                scripts: vec![renamed_script(vec![UnitDiff {
                    name: "class initializer".into(),
                    verdict: SemanticVerdict::Changed {
                        signature: false,
                        metadata: false,
                        body: true,
                    },
                    views: Vec::new(),
                }])],
                ..DiffReport::default()
            },
            &labels(),
        )
        .unwrap();
        assert!(
            initializer.contains(
                "lumen-swf-cli pcode old.swf demo.OldName --method 'class initializer'"
            ),
            "{initializer}"
        );
        assert!(
            initializer.contains(
                "(new side: lumen-swf-cli pcode new.swf demo.NewName --method 'class initializer')"
            ),
            "{initializer}"
        );
    }

    #[test]
    fn semantic_fields_clean_the_descriptor_out_of_the_field_name() {
        let field = FieldChange {
            field: "trait _x [PrivateNamespace(null,\"4\")] (slot)".into(),
            old: "QName(PrivateNamespace(null,\"4\"),\"_x\") slot [attributes 0] QName(PackageNamespace(\"\"),\"int\") [slot 10]".into(),
            new: "QName(PrivateNamespace(null,\"4\"),\"_x\") slot [attributes 0] QName(PackageNamespace(\"\"),\"Number\") [slot 10]".into(),
        };
        let render = |mode| {
            let report = DiffReport {
                mode,
                scripts: vec![ScriptDiff {
                    key: "demo.Example".into(),
                    language: ScriptLanguage::As3,
                    change: ScriptChange::Modified {
                        structure: vec![field.clone()],
                        units: Vec::new(),
                    },
                    frame_event_shifts: Vec::new(),
                }],
                ..DiffReport::default()
            };
            let mut text = Vec::new();
            format_unified(&report, &mut text, &RenderOptions::default()).unwrap();
            String::from_utf8(text).unwrap()
        };
        let semantic = render(ReportMode::Semantic);
        let script_block = semantic
            .split_once("[scripts]")
            .map(|(_, scripts)| scripts)
            .unwrap();
        assert!(
            script_block.contains("- trait _x [private] (slot):"),
            "{semantic}"
        );
        assert!(!script_block.contains("PrivateNamespace"), "{semantic}");
        assert!(!script_block.contains("[["), "{semantic}");
        // A p-code report keeps the descriptor exactly as stored.
        let pcode = render(ReportMode::Pcode);
        assert!(
            pcode.contains("- trait _x [PrivateNamespace(null,\"4\")] (slot):"),
            "{pcode}"
        );

        // Standalone descriptors simplify without producing a second pair of brackets.
        assert_eq!(readable_line("PrivateNamespace(null,\"4\")"), "private");
        assert_eq!(readable_line("[PrivateNamespace(null,\"4\")]"), "[private]");
    }

    #[test]
    fn the_changes_summary_cleans_semantic_structure_fields() {
        // The `# Changes` overview prints the structure field of every changed script. In
        // semantic mode its AS3 trait keys must be cleaned like the `[scripts]` body, while a
        // p-code report and an AS2 script keep the descriptor verbatim.
        let field = FieldChange {
            field: "trait _myChangePending [PrivateNamespace(null,\"4\")] (slot)".into(),
            old: "QName(PrivateNamespace(null,\"4\"),\"_myChangePending\") slot".into(),
            new: "QName(PrivateNamespace(null,\"4\"),\"_myChangePending\") const".into(),
        };
        let report = |mode, language| DiffReport {
            mode,
            scripts: vec![ScriptDiff {
                key: "com.QQ.angel.plugs.Combat.CombatPlugin".into(),
                language,
                change: ScriptChange::Modified {
                    structure: vec![field.clone()],
                    units: Vec::new(),
                },
                frame_event_shifts: Vec::new(),
            }],
            ..DiffReport::default()
        };
        let summary_of = |report: &DiffReport| {
            let mut text = Vec::new();
            format_stat(report, &mut text, &RenderOptions::default()).unwrap();
            let text = String::from_utf8(text).unwrap();
            text.split("\n[scripts]").next().unwrap().to_owned()
        };

        let semantic = summary_of(&report(ReportMode::Semantic, ScriptLanguage::As3));
        assert!(semantic.contains("[private]"), "{semantic}");
        assert!(!semantic.contains("PrivateNamespace"), "{semantic}");
        assert!(!semantic.contains("[["), "{semantic}");

        let pcode = summary_of(&report(ReportMode::Pcode, ScriptLanguage::As3));
        assert!(pcode.contains("PrivateNamespace(null,\"4\")"), "{pcode}");

        // AS2 units are plain source labels, never ABC descriptors: the overview keeps them.
        let as2 = summary_of(&DiffReport {
            mode: ReportMode::Semantic,
            scripts: vec![ScriptDiff {
                key: "frame_1".into(),
                language: ScriptLanguage::As2,
                change: ScriptChange::Modified {
                    structure: Vec::new(),
                    units: vec![modified_unit("on(release)")],
                },
                frame_event_shifts: Vec::new(),
            }],
            ..DiffReport::default()
        });
        assert!(as2.contains("frame_1 on(release)"), "{as2}");
    }

    #[test]
    fn an_as_view_keeps_decompiled_source_verbatim() {
        // Decompiled source is not ABC descriptor text: a string literal that happens to look
        // like `QName(...)`, `[flags 00]`, or `[attributes 0]` must survive byte for byte.
        let source =
            "var s:String = 'QName(PackageNamespace(\"demo\"),\"run\") [flags 00] [attributes 0]';";
        let hunk = |note: &str, line: &str| TextHunk {
            old_start: 0,
            old_lines: 0,
            new_start: 1,
            new_lines: 1,
            header_note: Some(note.into()),
            lines: vec![DiffLine::Insert(line.into())],
        };
        let report = DiffReport {
            mode: ReportMode::Semantic,
            scripts: vec![ScriptDiff {
                key: "demo.Example".into(),
                language: ScriptLanguage::As3,
                change: ScriptChange::Modified {
                    structure: Vec::new(),
                    units: vec![UnitDiff {
                        name: "static run".into(),
                        verdict: SemanticVerdict::Changed {
                            signature: false,
                            metadata: false,
                            body: true,
                        },
                        views: vec![
                            CodeViewDiff {
                                kind: CodeViewKind::As,
                                fallback: None,
                                pcode_similarity_bps: None,
                                hunks: vec![hunk("static run [as]", source)],
                            },
                            CodeViewDiff {
                                kind: CodeViewKind::NormalizedPcode,
                                fallback: None,
                                pcode_similarity_bps: None,
                                hunks: vec![hunk(
                                    "static run [normalized p-code]",
                                    "QName(PackageNamespace(\"demo\"),\"run\") method [attributes 0] () -> QName(PackageNamespace(\"\"),\"void\") [flags 00]",
                                )],
                            },
                        ],
                    }],
                },
                frame_event_shifts: Vec::new(),
            }],
            ..DiffReport::default()
        };
        let mut text = Vec::new();
        format_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains(&format!("+{source}")), "{text}");
        // The p-code view still goes through the semantic cleanup.
        assert!(text.contains("+demo.run method () -> void"), "{text}");
    }

    #[test]
    fn an_as_view_cleans_synthetic_headers_while_keeping_decompiled_source_verbatim() {
        let sig = "signature method [attributes 0] (QName(PackageNamespace(\"demo\"),\"Arg\")) -> QName(PackageNamespace(\"\"),\"void\") [flags 00]";
        let source =
            "var s:String = 'QName(PackageNamespace(\"demo\"),\"run\") [flags 00] [attributes 0]';";
        let report = |mode| DiffReport {
            mode,
            scripts: vec![ScriptDiff {
                key: "demo.Example".into(),
                language: ScriptLanguage::As3,
                change: ScriptChange::Modified {
                    structure: Vec::new(),
                    units: vec![UnitDiff {
                        name: "run".into(),
                        verdict: SemanticVerdict::Changed {
                            signature: false,
                            metadata: false,
                            body: true,
                        },
                        views: vec![CodeViewDiff {
                            kind: CodeViewKind::As,
                            fallback: None,
                            pcode_similarity_bps: None,
                            hunks: vec![TextHunk {
                                old_start: 1,
                                old_lines: 1,
                                new_start: 1,
                                new_lines: 2,
                                header_note: None,
                                lines: vec![
                                    DiffLine::Context(sig.into()),
                                    DiffLine::Insert(source.into()),
                                ],
                            }],
                        }],
                    }],
                },
                frame_event_shifts: Vec::new(),
            }],
            ..DiffReport::default()
        };

        let render = |mode| {
            let mut text = Vec::new();
            format_unified(&report(mode), &mut text, &RenderOptions::default()).unwrap();
            String::from_utf8(text).unwrap()
        };

        let semantic = render(ReportMode::Semantic);
        assert!(semantic.contains(" signature (demo.Arg) -> void\n"), "{semantic}");
        assert!(semantic.contains(&format!("+{source}\n")), "{semantic}");

        let pcode = render(ReportMode::Pcode);
        assert!(pcode.contains(&format!(" {sig}\n")), "{pcode}");
        assert!(pcode.contains(&format!("+{source}\n")), "{pcode}");
    }

    #[test]
    fn as_source_metadata_is_not_rewritten_outside_the_declaration_header() {
        let report = DiffReport {
            scripts: vec![script(
                Vec::new(),
                vec![UnitDiff {
                    name: "run".into(),
                    verdict: SemanticVerdict::Changed {
                        signature: false,
                        metadata: false,
                        body: true,
                    },
                    views: vec![CodeViewDiff {
                        kind: CodeViewKind::As,
                        fallback: None,
                        pcode_similarity_bps: None,
                        hunks: vec![TextHunk {
                            old_start: 1,
                            old_lines: 2,
                            new_start: 1,
                            new_lines: 2,
                            header_note: None,
                            lines: vec![
                                DiffLine::Context("var xml =".into()),
                                DiffLine::Insert("metadata QName(PackageNamespace(\"\"),\"x\") [flags 00]".into()),
                            ],
                        }],
                    }],
                }],
            )],
            ..DiffReport::default()
        };
        let text = String::from_utf8({
            let mut out = Vec::new();
            format_unified(&report, &mut out, &RenderOptions::default()).unwrap();
            out
        }).unwrap();
        assert!(text.contains("+metadata QName(PackageNamespace(\"\"),\"x\") [flags 00]"), "{text}");
    }

    #[test]
    fn whole_script_hunks_clean_private_trait_names_and_keep_as_source_verbatim() {
        let trait_line = "trait flag$field [PrivateNamespace(null,\"50\")] (slot): QName(PrivateNamespace(null,\"50\"),\"flag$field\") slot [attributes 0] QName(PackageNamespace(\"\"),\"uint\") [slot 1]";
        let sig = "signature method [attributes 0] () -> QName(PackageNamespace(\"\"),\"void\") [flags 00]";
        let source = "trace('QName(PackageNamespace(\"demo\"),\"x\") [flags 00]');";
        let report = |mode| DiffReport {
            mode,
            scripts: vec![ScriptDiff {
                key: "demo.Added".into(),
                language: ScriptLanguage::As3,
                change: ScriptChange::Added {
                    hunks: vec![
                        TextHunk {
                            old_start: 0,
                            old_lines: 0,
                            new_start: 1,
                            new_lines: 1,
                            header_note: Some("structure".into()),
                            lines: vec![DiffLine::Insert(trait_line.into())],
                        },
                        TextHunk {
                            old_start: 0,
                            old_lines: 0,
                            new_start: 1,
                            new_lines: 2,
                            header_note: Some("run [as]".into()),
                            lines: vec![
                                DiffLine::Insert(sig.into()),
                                DiffLine::Insert(source.into()),
                            ],
                        },
                    ],
                },
                frame_event_shifts: Vec::new(),
            }],
            ..DiffReport::default()
        };

        let render = |mode| {
            let mut text = Vec::new();
            format_unified(&report(mode), &mut text, &RenderOptions::default()).unwrap();
            String::from_utf8(text).unwrap()
        };

        let semantic = render(ReportMode::Semantic);
        assert!(
            semantic.contains("+trait flag$field [private] (slot): slot uint [slot 1]\n"),
            "{semantic}"
        );
        assert!(!semantic.contains("PrivateNamespace"), "{semantic}");
        assert!(semantic.contains("+signature () -> void\n"), "{semantic}");
        assert!(semantic.contains(&format!("+{source}\n")), "{semantic}");

        let pcode = render(ReportMode::Pcode);
        assert!(pcode.contains(&format!("+{trait_line}\n")), "{pcode}");
        assert!(pcode.contains(&format!("+{sig}\n")), "{pcode}");
    }

    #[test]
    fn incomplete_wording_is_source_agnostic() {
        // Incompleteness also covers untraversable sprites, not just ABC containers, so the
        // byte comparison line must not claim the bytes are an ABC.
        let report = DiffReport {
            incomplete: vec![
                ScriptIncomplete {
                    side: "both".into(),
                    location: "[0]".into(),
                    reason: "DefineSprite could not be traversed".into(),
                    raw_bytes_differ: Some(true),
                },
                ScriptIncomplete {
                    side: "both".into(),
                    location: "[1]".into(),
                    reason: "DefineSprite could not be traversed".into(),
                    raw_bytes_differ: Some(false),
                },
                ScriptIncomplete {
                    side: "new".into(),
                    location: "[2]".into(),
                    reason: "ABC failed to parse".into(),
                    raw_bytes_differ: None,
                },
            ],
            ..DiffReport::default()
        };
        let mut text = Vec::new();
        format_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("raw bytes differ"), "{text}");
        assert!(text.contains("raw bytes identical"), "{text}");
        assert!(text.contains("raw bytes unavailable on one side"), "{text}");
        assert!(!text.contains("raw ABC bytes"), "{text}");
    }

    #[test]
    fn per_unit_fallback_hint_pairs_side_and_key_and_preserves_footer() {
        let fallback_view = |reason| CodeViewDiff {
            kind: CodeViewKind::NormalizedPcode,
            fallback: Some(reason),
            pcode_similarity_bps: None,
            hunks: Vec::new(),
        };
        let render = |report: &DiffReport| {
            let mut text = Vec::new();
            format_unified(report, &mut text, &labels()).unwrap();
            String::from_utf8(text).unwrap()
        };

        // 1) Added fallback unit inside a renamed script must point to new.swf + new_key,
        // and must NOT suppress the footer tip for a sibling two-sided method.
        let added_and_sibling = DiffReport {
            scripts: vec![renamed_script(vec![
                UnitDiff {
                    name: "static added".into(),
                    verdict: SemanticVerdict::Added,
                    views: vec![fallback_view(FallbackReason::NewDegraded)],
                },
                modified_unit("static run"),
            ])],
            ..DiffReport::default()
        };
        let text = render(&added_and_sibling);
        assert!(
            text.contains("    # inspect: lumen-swf-cli pcode new.swf demo.NewName --method 'static added'"),
            "{text}"
        );
        assert!(
            !text.contains("old.swf demo.NewName"),
            "old file must never be paired with new class key: {text}"
        );
        assert!(
            text.contains("# Tip: inspect bytecode with: lumen-swf-cli pcode old.swf demo.OldName --method 'static run' (new side: lumen-swf-cli pcode new.swf demo.NewName --method 'static run')"),
            "footer must remain visible for sibling two-sided unit: {text}"
        );

        // 2) Removed fallback unit inside a renamed script must point to old.swf + old_key.
        let removed_only = DiffReport {
            scripts: vec![renamed_script(vec![UnitDiff {
                name: "static gone".into(),
                verdict: SemanticVerdict::Removed,
                views: vec![fallback_view(FallbackReason::OldDegraded)],
            }])],
            ..DiffReport::default()
        };
        let text = render(&removed_only);
        assert!(
            text.contains("    # inspect: lumen-swf-cli pcode old.swf demo.OldName --method 'static gone'"),
            "{text}"
        );
        assert!(!text.contains("new.swf"), "{text}");
        // Single identical command is already printed per unit, so footer is not duplicated.
        assert!(!text.contains("# Tip:"), "{text}");

        // 3) Renamed modified unit where only old side degraded names old.swf + old_key per unit,
        // and keeps the two-sided footer so new.swf + new_key stays discoverable.
        let renamed_old_degraded = DiffReport {
            scripts: vec![renamed_script(vec![UnitDiff {
                name: "static run".into(),
                verdict: SemanticVerdict::Changed {
                    signature: false,
                    metadata: false,
                    body: true,
                },
                views: vec![fallback_view(FallbackReason::OldDegraded)],
            }])],
            ..DiffReport::default()
        };
        let text = render(&renamed_old_degraded);
        assert!(
            text.contains("    # inspect: lumen-swf-cli pcode old.swf demo.OldName --method 'static run'"),
            "{text}"
        );
        assert!(
            text.contains("# Tip: inspect bytecode with: lumen-swf-cli pcode old.swf demo.OldName --method 'static run' (new side: lumen-swf-cli pcode new.swf demo.NewName --method 'static run')"),
            "{text}"
        );

        // 4) Renamed modified unit where only new side degraded names new.swf + new_key per unit.
        let renamed_new_degraded = DiffReport {
            scripts: vec![renamed_script(vec![UnitDiff {
                name: "static run".into(),
                verdict: SemanticVerdict::Changed {
                    signature: false,
                    metadata: false,
                    body: true,
                },
                views: vec![fallback_view(FallbackReason::NewDegraded)],
            }])],
            ..DiffReport::default()
        };
        let text = render(&renamed_new_degraded);
        assert!(
            text.contains("    # inspect: lumen-swf-cli pcode new.swf demo.NewName --method 'static run'"),
            "{text}"
        );
    }

    #[test]
    fn semantic_cleanup_leaves_non_descriptor_fields_and_metadata_verbatim() {
        use crate::diff::{AbcMetaChange, AbcMetaDiff};

        let tricky = "QName(PackageNamespace(\"\"),\"Foo\") [flags 00] [attributes 0]";
        let report = DiffReport {
            mode: ReportMode::Semantic,
            abc: vec![AbcMetaDiff {
                location: "[0]".into(),
                change: AbcMetaChange::Modified {
                    details: vec![FieldChange {
                        field: "name".into(),
                        old: "plain".into(),
                        new: tricky.into(),
                    }],
                },
            }],
            scripts: vec![
                script(
                    vec![
                        FieldChange {
                            field: "trait item (slot) metadata".into(),
                            old: "old".into(),
                            new: tricky.into(),
                        },
                        FieldChange {
                            field: format!("trait {tricky} (slot)"),
                            old: "QName(PackageNamespace(\"\"),\"int\")".into(),
                            new: "QName(PackageNamespace(\"\"),\"Number\")".into(),
                        },
                    ],
                    vec![UnitDiff {
                        name: tricky.into(),
                        verdict: SemanticVerdict::Changed {
                            signature: false,
                            metadata: true,
                            body: false,
                        },
                        views: vec![CodeViewDiff {
                            kind: CodeViewKind::As,
                            fallback: None,
                            pcode_similarity_bps: None,
                            hunks: vec![TextHunk {
                                old_start: 1,
                                old_lines: 1,
                                new_start: 1,
                                new_lines: 1,
                                header_note: None,
                                lines: vec![
                                    DiffLine::Delete(format!("metadata {tricky}")),
                                    DiffLine::Insert(format!("metadata {tricky} v2")),
                                ],
                            }],
                        }],
                    }],
                ),
                ScriptDiff {
                    key: "demo.Whole".into(),
                    language: ScriptLanguage::As3,
                    change: ScriptChange::Added {
                        hunks: vec![TextHunk {
                            old_start: 0,
                            old_lines: 0,
                            new_start: 1,
                            new_lines: 1,
                            header_note: Some("structure".into()),
                            lines: vec![DiffLine::Insert(format!(
                                "trait _x [PrivateNamespace(null,\"4\")] (slot) metadata: {tricky}"
                            ))],
                        }],
                    },
                    frame_event_shifts: Vec::new(),
                },
            ],
            ..DiffReport::default()
        };
        let mut text = Vec::new();
        format_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();

        assert!(text.contains(&format!("+ name: {tricky}\n")), "{text}");
        assert!(
            text.contains(&format!("+ trait item (slot) metadata: {tricky}\n")),
            "{text}"
        );
        assert!(
            text.contains(&format!("- trait {tricky} (slot): int\n")),
            "{text}"
        );
        assert!(text.contains(&format!("  {tricky} (metadata changed)\n")), "{text}");
        assert!(text.contains(&format!("-metadata {tricky}\n")), "{text}");
        assert!(
            text.contains(&format!("+trait _x [private] (slot) metadata: {tricky}\n")),
            "{text}"
        );
    }

    #[test]
    fn raw_mode_omits_fabricated_empty_lines_on_one_sided_field_changes() {
        let report = DiffReport {
            mode: ReportMode::Pcode,
            swf: vec![
                FieldChange {
                    field: "metadata".into(),
                    old: String::new(),
                    new: "(empty)".into(),
                },
                FieldChange {
                    field: "background_color".into(),
                    old: "#ffffff".into(),
                    new: String::new(),
                },
            ],
            scripts: vec![script(
                vec![
                    FieldChange {
                        field: "trait added (slot)".into(),
                        old: String::new(),
                        new: "QName(PackageNamespace(\"\"),\"added\") slot".into(),
                    },
                    FieldChange {
                        field: "trait gone (slot)".into(),
                        old: "QName(PackageNamespace(\"\"),\"gone\") slot".into(),
                        new: String::new(),
                    },
                ],
                Vec::new(),
            )],
            ..DiffReport::default()
        };
        let mut text = Vec::new();
        format_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();

        assert!(text.contains("+ metadata: (empty)\n"), "{text}");
        assert!(!text.contains("- metadata:"), "{text}");
        assert!(text.contains("- background_color: #ffffff\n"), "{text}");
        assert!(!text.contains("+ background_color:"), "{text}");
        assert!(
            text.contains("+ trait added (slot): QName(PackageNamespace(\"\"),\"added\") slot\n"),
            "{text}"
        );
        assert!(!text.contains("- trait added (slot):"), "{text}");
        assert!(
            text.contains("- trait gone (slot): QName(PackageNamespace(\"\"),\"gone\") slot\n"),
            "{text}"
        );
        assert!(!text.contains("+ trait gone (slot):"), "{text}");
    }
}
