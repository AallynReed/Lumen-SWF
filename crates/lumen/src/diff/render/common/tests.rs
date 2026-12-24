//! Unit tests for the shared render helpers: view header handling, field change lines,
//! flattened unit notes, inspect hint targeting, and namespace descriptor cleanup.

use super::super::super::{
    DiffLine, FieldChange, TextHunk,
};
use super::*;

fn hunk(old_start: usize, new_start: usize, lines: Vec<DiffLine>) -> TextHunk {
    TextHunk {
        old_start,
        old_lines: 1,
        new_start,
        new_lines: 1,
        header_note: None,
        lines,
    }
}

fn ctx(text: &str) -> DiffLine {
    DiffLine::Context(text.into())
}

fn ins(text: &str) -> DiffLine {
    DiffLine::Insert(text.into())
}

fn del(text: &str) -> DiffLine {
    DiffLine::Delete(text.into())
}

#[test]
fn view_header_stops_at_body_signature_lines() {
    // A body line that starts with `signature ` after the body began must stay verbatim.
    let sig = "signature method [attributes 0] () -> QName(PackageNamespace(\"\"),\"void\") [flags 00]";
    let body = "signature = QName(PackageNamespace(\"x\"),\"y\") [flags 00]";
    let lines = view_lines(
        &hunk(1, 1, vec![ctx(sig), ins(body)]),
        true,
        TextMode::Semantic,
    );
    assert_eq!(lines[0].1, "signature () -> void");
    assert_eq!(lines[1].1, body, "body signature line must not be cleaned");

    // Nested body line `signature nested` alone (no synthetic header in this hunk).
    let h = hunk(3, 3, vec![ins("signature nested QName(PackageNamespace(\"x\"),\"y\") [flags 00]")]);
    let lines = view_lines(&h, true, TextMode::Semantic);
    assert_eq!(lines[0].1, "signature nested QName(PackageNamespace(\"x\"),\"y\") [flags 00]");

    // Source declaration/assignment of a member named `signature`: `signature = ...` and a
    // quoted string starting with `signature ` are body text, never a synthetic header.
    let assign = "signature = QName(PackageNamespace(\"x\"),\"y\") [flags 00];";
    let quoted = "var s:String = \"signature (a) -> QName(PackageNamespace(\\\"x\\\"),\\\"y\\\") [flags 00]\";";
    let lines = view_lines(
        &hunk(
            1,
            1,
            vec![del(sig), ins(assign), ins(quoted)],
        ),
        true,
        TextMode::Semantic,
    );
    assert_eq!(lines[0].1, "signature () -> void");
    assert_eq!(lines[1].1, assign);
    assert_eq!(lines[2].1, quoted);

    // A synthetic signature followed by metadata header and then a body line that looks like a
    // second signature line: only the first signature and the metadata line are cleaned.
    let lines = view_lines(
        &hunk(
            1,
            1,
            vec![
                ctx(sig),
                ins("metadata QName(PackageNamespace(\"x\"),\"y\") [flags 00]"),
                ins("signature (arg) -> QName(PackageNamespace(\"p\"),\"T\") [flags 00]"),
            ],
        ),
        true,
        TextMode::Semantic,
    );
    assert_eq!(lines[0].1, "signature () -> void");
    assert_eq!(lines[1].1, "metadata QName(PackageNamespace(\"x\"),\"y\") [flags 00]");
    // A second signature-shaped body line stays verbatim: one signature and one metadata line
    // are the entire synthetic header.
    assert_eq!(
        lines[2].1,
        "signature (arg) -> QName(PackageNamespace(\"p\"),\"T\") [flags 00]"
    );
}

#[test]
fn view_header_requires_signature_shape_and_at_most_one_metadata_line() {
    // Two metadata lines: the second is body.
    let meta = "metadata QName(PackageNamespace(\"x\"),\"y\") [flags 00]";
    let lines = view_lines(&hunk(1, 1, vec![ins(meta), ins(meta)]), true, TextMode::Semantic);
    assert_eq!(lines[0].1, meta);
    assert_eq!(lines[1].1, meta);
}

#[test]
fn field_lines_skip_dual_empty_only_in_semantic_mode() {
    let fields = vec![
        FieldChange {
            field: "Inner.implements".into(),
            old: String::new(),
            new: String::new(),
        },
        FieldChange {
            field: "Inner.protected namespace".into(),
            old: String::new(),
            new: String::new(),
        },
        FieldChange {
            field: "implements".into(),
            old: String::new(),
            new: "IFoo".into(),
        },
        FieldChange {
            field: "implements".into(),
            old: "IFoo".into(),
            new: String::new(),
        },
    ];
    let semantic = field_lines(&fields, TextMode::Semantic, DigestStyle::Full);
    assert_eq!(
        semantic,
        vec![
            ('+', "implements: IFoo".to_owned()),
            ('-', "implements: IFoo".to_owned()),
        ]
    );
    let raw = field_lines(&fields, TextMode::Raw, DigestStyle::Full);
    assert_eq!(raw.len(), 6);
    assert!(raw.iter().any(|(_, l)| l == "Inner.implements: "));
}

#[test]
fn parse_unit_note_recognizes_only_the_trailing_view_marker() {
    let note = parse_unit_note("run [as]").unwrap();
    assert_eq!(note.name, "run");
    assert_eq!(note.extension, "as");
    assert!(note.verbatim);

    // A method name containing a marker-shaped segment does not hijack the real tail marker.
    let note = parse_unit_note("foo [raw p-code] (x) [as]").unwrap();
    assert_eq!(note.name, "foo [raw p-code] (x)");
    assert_eq!(note.title, "foo [raw p-code] (x) [as]");
    assert_eq!(note.extension, "as");
    assert!(note.verbatim);

    // Marker inside the name with a trailing note suffix that is not parenthesized: no unit note.
    assert!(parse_unit_note("foo [raw p-code] trailing").is_none());
    // Structure hunk has no view marker.
    assert!(parse_unit_note("structure").is_none());

    // A trailing marker with fallback and extra suffixes is accepted when it is the last
    // legitimate marker even though the unit name itself contains marker-shaped text.
    let note = parse_unit_note(
        "run [raw p-code] name [as] (fallback: old body degraded) (ActionScript unavailable)",
    )
    .unwrap();
    assert_eq!(note.name, "run [raw p-code] name");
    assert_eq!(note.extension, "as");
    assert!(note.verbatim);
    assert!(note.title.ends_with("(fallback: old body degraded) (ActionScript unavailable)"));
}

#[test]
fn verbatim_flag_comes_from_the_trailing_marker_not_name_text() {
    // Method name contains `[raw p-code]`, but the real view is `.as`: body is still verbatim.
    let note = "run [raw p-code] [as]";
    assert!(parse_unit_note(note).unwrap().verbatim);
    // Method name contains `[as]`, real view is normalized p-code: body must be cleaned.
    let note = "run [as] [normalized p-code]";
    let parsed = parse_unit_note(note).unwrap();
    assert_eq!(parsed.extension, "pcode");
    assert!(!parsed.verbatim);
    assert_eq!(parsed.name, "run [as]");
}

#[test]
fn trivial_initializer_accepts_nested_class_prefix_but_not_user_methods() {
    let hunk = |note: &str| TextHunk {
        old_start: 0,
        old_lines: 0,
        new_start: 1,
        new_lines: 1,
        header_note: Some(note.into()),
        lines: vec![DiffLine::Insert("signature () -> * [flags 00]".into())],
    };
    assert!(trivial_initializer(&hunk("class initializer [as]")));
    assert!(trivial_initializer(&hunk("demo::Inner.class initializer [as]")));
    assert!(trivial_initializer(&hunk("Inner#2.instance initializer [as]")));
    assert!(trivial_initializer(&hunk(
        "ProtectedNamespace(\"pkg:Cls\")::Inner.class initializer [as]"
    )));
    // A user method whose name merely ends in `initializer` must be kept.
    assert!(!trivial_initializer(&hunk("class static initializer [as]")));
    assert!(!trivial_initializer(&hunk("reclass initializer [as]")));
    assert!(!trivial_initializer(&hunk("Outer.static class initializer [as]")));
    assert!(!trivial_initializer(&hunk("Outer..class initializer [as]")));
}

#[test]
fn hint_targets_use_cli_resolvable_names() {
    // Tagged and duplicate script keys must be stripped to the CLI entry name.
    assert_eq!(hint_script_name("demo.Example [game.swf]"), "demo.Example");
    assert_eq!(hint_script_name("demo.Example #2"), "demo.Example");
    assert_eq!(hint_script_name("demo.Example [game.swf] #2"), "demo.Example");
    assert_eq!(hint_script_name("demo.Example"), "demo.Example");

    // A namespace-qualified method display marks a same-local collision in the script, so the
    // CLI ordinal is unknowable and no method hint may be emitted.
    assert_eq!(
        hint_method("PrivateNamespace(\"Main$priv#s0\")::Inner.go"),
        None
    );
    // Two-level nested class is not addressable by CLI method labels: suppress the hint.
    assert_eq!(hint_method("Outer.Inner.go"), None);
    assert_eq!(unit_class("Main", "Outer.Inner.go"), None);
    // No namespace descriptor, plain top-level method.
    assert_eq!(hint_method("static run"), Some("static run"));
}

#[test]
fn unreadable_outer_qname_is_kept_verbatim() {
    // The outer QName is unparseable, yet contains a descriptor-shaped inner
    // `ProtectedNamespace(...)::` fragment. Its extent is preserved byte-for-byte instead of
    // becoming a garbled half-cleaned `QName(..., protected z)`.
    let line = "QName(ExplicitNamespace(\"x\"), ProtectedNamespace(\"p\")::z) [flags 00]";
    let cleaned = super::super::text::readable_line(line);
    assert!(
        cleaned.starts_with("QName(ExplicitNamespace(\"x\"), ProtectedNamespace(\"p\")::z)"),
        "{cleaned}"
    );
    assert!(!cleaned.contains("protected z"), "{cleaned}");
    // A readable outer QName still collapses while a following inner namespace is untouched.
    let readable = "QName(PackageNamespace(\"demo\"),\"run\") QName(ExplicitNamespace(\"x\"),\"y\")";
    assert_eq!(
        super::super::text::readable_line(readable),
        "demo.run QName(ExplicitNamespace(\"x\"),\"y\")"
    );
    // Unbalanced QName keeps the remaining tail verbatim.
    let unbalanced = "QName(PackageNamespace(\"demo\"),\"run\" [flags 00]";
    assert_eq!(super::super::text::readable_line(unbalanced), unbalanced);
}

#[test]
fn trait_field_only_drops_an_owner_with_the_same_local_and_namespace() {
    let readable = super::super::text::readable_line;

    // Exact same namespace: the repeated trait QName is dropped.
    assert_eq!(
        readable(
            "trait _x [PrivateNamespace(null,\"4\")] (slot): QName(PrivateNamespace(null,\"4\"),\"_x\") slot [attributes 0]"
        ),
        "trait _x [private] (slot): slot"
    );

    // Same local name in a different namespace is a real field type, not the owner prefix.
    let other_ns = readable(
        "trait _x [PrivateNamespace(null,\"4\")] (slot): QName(PrivateNamespace(null,\"5\"),\"_x\") slot",
    );
    assert!(
        other_ns.contains("trait _x [private] (slot): private _x slot"),
        "{other_ns}"
    );
    assert!(!other_ns.contains("(slot): slot"), "{other_ns}");

    // Substring containment must not drop a QName whose local name merely appears inside the
    // owner display (`run` contains `un`).
    let substring = readable(
        "trait run (method): QName(PackageNamespace(\"demo\"),\"un\") method",
    );
    assert_eq!(substring, "trait run (method): demo.un method");

    // Nested/static owner display matches its own local name and explicit namespace.
    assert_eq!(
        readable(
            "trait ProtectedNamespace(\"p\")::Inner.static run (method): QName(ProtectedNamespace(\"p\"),\"run\") method"
        ),
        "trait p::Inner.static run (method): method"
    );
    let wrong_ns = readable(
        "trait ProtectedNamespace(\"p\")::Inner.static run (method): QName(ProtectedNamespace(\"q\"),\"run\") method",
    );
    assert!(wrong_ns.contains("protected run method"), "{wrong_ns}");

    // An unqualified owner display can only stand for the null/default package namespace.
    // A same-named type in another package must keep its qualified type, not collapse to the
    // owner's bare local name.
    let other_package = readable(
        "trait foo (slot): QName(PackageNamespace(\"other\"),\"foo\") slot",
    );
    assert_eq!(other_package, "trait foo (slot): other.foo slot");
    assert_eq!(
        readable("trait foo (slot): QName(null,\"foo\") slot"),
        "trait foo (slot): slot"
    );
    assert_eq!(
        readable("trait foo (slot): QName(PackageNamespace(\"\"),\"foo\") slot"),
        "trait foo (slot): slot"
    );
}

#[test]
fn protected_calls_keep_distinct_owners_after_cleanup() {
    let mid = r#"callproperty QName(ProtectedNamespace("Mid"),"pf") 0"#;
    let top = r#"callproperty QName(ProtectedNamespace("Top"),"pf") 0"#;
    let lines = view_lines(&hunk(9, 9, vec![del(mid), ins(top)]), false, TextMode::Semantic);
    assert_eq!(lines[0].1, mid);
    assert_eq!(lines[1].1, top);
}

#[test]
fn view_cleanup_restores_colliding_owner_namespace_lines_across_prefixes() {
    let line_ns4 = "trait _x [PrivateNamespace(null,\"4\")] (slot): QName(PrivateNamespace(null,\"4\"),\"_x\") slot [attributes 0]";
    let line_ns5 = "trait _x [PrivateNamespace(null,\"5\")] (slot): QName(PrivateNamespace(null,\"5\"),\"_x\") slot [attributes 0]";
    let line_ns6 = "trait _x [PrivateNamespace(null,\"6\")] (slot): QName(PrivateNamespace(null,\"6\"),\"_x\") slot [attributes 0]";
    let lines = view_lines(
        &hunk(
            1,
            1,
            vec![ctx(line_ns4), del(line_ns5), ins(line_ns6)],
        ),
        false,
        TextMode::Semantic,
    );
    // All three clean to the same text, so the distinct namespaces must stay visible.
    for (_, text) in &lines {
        assert!(text.contains("PrivateNamespace"), "{text}");
        assert!(!text.contains("[private]"), "{text}");
    }
    assert!(lines[0].1.contains("\"4\""), "{}", lines[0].1);
    assert!(lines[1].1.contains("\"5\""), "{}", lines[1].1);
    assert!(lines[2].1.contains("\"6\""), "{}", lines[2].1);

    // Duplicate identical raw lines are not a collision: they still clean normally.
    let duplicate = view_lines(
        &hunk(1, 1, vec![ctx(line_ns4), ins(line_ns4)]),
        false,
        TextMode::Semantic,
    );
    assert_eq!(
        duplicate.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
        vec![
            "trait _x [private] (slot): slot",
            "trait _x [private] (slot): slot",
        ]
    );

    // A repeated raw line joining a distinct colliding raw restores every occurrence of both,
    // while an unrelated line whose cleaned form is unique stays cleaned.
    let unique = "trait _z [ProtectedNamespace(\"p\")] (slot): QName(ProtectedNamespace(\"p\"),\"_z\") slot";
    let mixed = view_lines(
        &hunk(
            1,
            1,
            vec![ctx(line_ns4), del(line_ns5), ins(line_ns4), ins(unique)],
        ),
        false,
        TextMode::Semantic,
    );
    assert!(mixed[0].1.contains("\"4\""), "{}", mixed[0].1);
    assert!(mixed[1].1.contains("\"5\""), "{}", mixed[1].1);
    assert!(mixed[2].1.contains("\"4\""), "{}", mixed[2].1);
    assert_eq!(mixed[3].1, "trait _z [p] (slot): slot");
}

#[test]
fn whole_script_cleanups_map_collisions_across_hunks_of_one_view_only() {
    let line_ns4 = "trait _x [PrivateNamespace(null,\"4\")] (slot): QName(PrivateNamespace(null,\"4\"),\"_x\") slot";
    let line_ns5 = "trait _x [PrivateNamespace(null,\"5\")] (slot): QName(PrivateNamespace(null,\"5\"),\"_x\") slot";
    let hunks = vec![
        TextHunk {
            header_note: Some("run [normalized p-code]".into()),
            ..hunk(1, 1, vec![del(line_ns4)])
        },
        TextHunk {
            header_note: Some("run [normalized p-code]".into()),
            ..hunk(1, 1, vec![ins(line_ns5)])
        },
        TextHunk {
            header_note: Some("other [normalized p-code]".into()),
            ..hunk(1, 1, vec![ins(line_ns4)])
        },
    ];
    let cleanups = whole_script_cleanups(&hunks, TextMode::Semantic);
    let first = view_lines_with(&hunks[0], false, TextMode::Semantic, &cleanups[0]);
    let second = view_lines_with(&hunks[1], false, TextMode::Semantic, &cleanups[1]);
    let separate_view = view_lines_with(&hunks[2], false, TextMode::Semantic, &cleanups[2]);
    // Two hunks of the same view collide, so both keep their raw namespace.
    assert!(first[0].1.contains("PrivateNamespace"), "{}", first[0].1);
    assert!(second[0].1.contains("PrivateNamespace"), "{}", second[0].1);
    // Another view's line was the only one in its group: it cleans normally.
    assert_eq!(separate_view[0].1, "trait _x [private] (slot): slot");
}

#[test]
fn hint_targets_skip_methods_that_resolve_to_the_same_cli_label() {
    use super::super::super::{
        CodeViewDiff, CodeViewKind, DiffReport, FallbackReason, RenderOptions, ScriptChange,
        ScriptDiff, ScriptLanguage, SemanticVerdict, UnitDiff,
    };

    let modified = |name: &str| UnitDiff {
        name: name.into(),
        verdict: SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true,
        },
        views: Vec::new(),
    };
    let fallback = |name: &str| UnitDiff {
        name: name.into(),
        verdict: SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true,
        },
        views: vec![CodeViewDiff {
            kind: CodeViewKind::NormalizedPcode,
            fallback: Some(FallbackReason::OldDegraded),
            pcode_similarity_bps: None,
            hunks: Vec::new(),
        }],
    };
    let report = |units: Vec<UnitDiff>| DiffReport {
        scripts: vec![ScriptDiff {
            key: "demo.Example".into(),
            language: ScriptLanguage::As3,
            change: ScriptChange::Modified {
                structure: Vec::new(),
                units,
            },
            frame_event_shifts: Vec::new(),
        }],
        ..DiffReport::default()
    };
    let opts = RenderOptions {
        old_label: Some("old.swf".into()),
        new_label: Some("new.swf".into()),
        ..Default::default()
    };

    // Same CLI method label in two namespaces: no ambiguous method hint is emitted.
    let ambiguous = report(vec![
        modified("ProtectedNamespace(\"p\")::run"),
        modified("PrivateNamespace(\"q\")::run"),
    ]);
    assert!(footer_tip(&ambiguous, &opts).is_none());
    let ScriptDiff {
        change: ScriptChange::Modified { units, .. },
        ..
    } = &ambiguous.scripts[0]
    else {
        unreachable!()
    };
    assert!(unique_hint_method(&units[0], units).is_none());
    // Even alone in the report, the namespace-qualified label cannot address a CLI ordinal.
    assert!(unique_hint_method(&units[0], &units[..1]).is_none());
    // Duplicate plain labels differing only by the display suffix are equally ambiguous.
    let plain_duplicates = report(vec![modified("run"), modified("run #2")]);
    let ScriptDiff {
        change: ScriptChange::Modified { units, .. },
        ..
    } = &plain_duplicates.scripts[0]
    else {
        unreachable!()
    };
    assert!(unique_hint_method(&units[0], units).is_none());
    assert!(footer_tip(&plain_duplicates, &opts).is_none());

    // A per-unit fallback hint is also suppressed for the ambiguous method.
    let fallback_ambiguous = report(vec![
        fallback("ProtectedNamespace(\"p\")::run"),
        modified("PrivateNamespace(\"q\")::run"),
    ]);
    let mut text = Vec::new();
    super::super::readable::format_unified(&fallback_ambiguous, &mut text, &opts).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(!text.contains("inspect"), "{text}");
    assert!(!text.contains("# Tip"), "{text}");

    // A namespace-qualified unit means the script has a same-local sibling (even if that
    // sibling is unchanged and absent from the report), so no ambiguous hint is emitted.
    let namespace_qualified = report(vec![modified("ProtectedNamespace(\"p\")::run")]);
    assert!(footer_tip(&namespace_qualified, &opts).is_none());
    let ScriptDiff {
        change: ScriptChange::Modified { units, .. },
        ..
    } = &namespace_qualified.scripts[0]
    else {
        unreachable!()
    };
    assert!(unique_hint_method(&units[0], units).is_none());
}

#[test]
fn control_character_labels_do_not_emit_unreachable_literal_escapes() {
    use super::super::super::{
        DiffReport, RenderOptions, ScriptChange, ScriptDiff, ScriptLanguage, SemanticVerdict,
        UnitDiff,
    };
    let report = DiffReport {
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
                    views: Vec::new(),
                }],
            },
            frame_event_shifts: Vec::new(),
        }],
        ..DiffReport::default()
    };
    for bad in ["old\n.swf", "old\u{1}.swf", "old\u{1b}.swf"] {
        let opts = RenderOptions {
            old_label: Some(bad.into()),
            ..Default::default()
        };
        assert!(
            footer_tip(&report, &opts).is_none(),
            "label {bad:?} must be rejected, not escaped into a wrong path"
        );
    }
    let ok = RenderOptions {
        old_label: Some("old.swf".into()),
        ..Default::default()
    };
    let tip = footer_tip(&report, &ok).unwrap();
    assert!(tip.contains("old.swf"), "{tip}");
    // A tab is quoted literally by POSIX shell and survives `plain` unchanged.
    let tab = RenderOptions {
        old_label: Some("old\t.swf".into()),
        ..Default::default()
    };
    let tab_tip = footer_tip(&report, &tab).unwrap();
    assert!(tab_tip.contains("'old\t.swf'"), "{tab_tip:?}");
    assert!(!tab_tip.contains("\\t"), "{tab_tip:?}");
}
