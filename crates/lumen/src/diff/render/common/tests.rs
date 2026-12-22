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

    // PrivateNamespace-qualified nested method: script name + unqualified nested label.
    assert_eq!(
        unit_class("Main", "PrivateNamespace(\"Main$priv#s0\")::Inner.go"),
        Some("Main")
    );
    assert_eq!(
        hint_method("PrivateNamespace(\"Main$priv#s0\")::Inner.go"),
        Some("Inner.go")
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
