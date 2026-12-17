//! Compact option-surface contract for `lumen-swf-cli diff`.

mod common;

use std::io;
use std::path::Path;

use lumen::abc::{ns_kind, pool, Abc, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData};
use lumen::action::compile::{compile, Target};
use lumen::tags::code;
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf, Tag};

use common::TempDir;

enum LinkOutcome {
    Created,
    Unsupported(io::Error),
}

fn is_link_unsupported(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
    ) {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(1 | 5 | 50 | 1314)) {
        return true;
    }
    #[cfg(unix)]
    if matches!(err.raw_os_error(), Some(1 | 13 | 18 | 45 | 95)) {
        return true;
    }
    false
}

fn try_hard_link(src: &Path, dst: &Path) -> LinkOutcome {
    match std::fs::hard_link(src, dst) {
        Ok(()) => LinkOutcome::Created,
        Err(err) if is_link_unsupported(&err) => LinkOutcome::Unsupported(err),
        Err(err) => panic!("unexpected hard_link({src:?} -> {dst:?}) error: {err}"),
    }
}

fn try_symlink_file(src: &Path, dst: &Path) -> LinkOutcome {
    #[cfg(unix)]
    let res = std::os::unix::fs::symlink(src, dst);
    #[cfg(windows)]
    let res = std::os::windows::fs::symlink_file(src, dst);
    match res {
        Ok(()) => LinkOutcome::Created,
        Err(err) if is_link_unsupported(&err) => LinkOutcome::Unsupported(err),
        Err(err) => panic!("unexpected symlink({src:?} -> {dst:?}) error: {err}"),
    }
}

fn diff(root: &Path, args: &[&str]) -> common::Run {
    let mut all = vec!["diff"];
    all.extend_from_slice(args);
    common::cli(root, &all)
}

fn movie(value: &str) -> Vec<u8> {
    let source = format!("trace(\"{value}\");");
    let bytes = compile(&source, 10, Target::Actions, &[], None)
        .unwrap()
        .actions
        .to_bytes();
    common::swf(vec![Tag::new(code::DO_ACTION, bytes)])
}

/// zlib stream with one stored block of four premultiplied ARGB bytes.
fn zlib(data: [u8; 4]) -> Vec<u8> {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &data {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    let mut out = vec![0x78, 0x01, 0x01, 4, 0, 0xfb, 0xff];
    out.extend_from_slice(&data);
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

/// Two 1x1 images; id 4 is exported as `images_2`, colliding with id 2's `images:2` stem.
fn images(pixels: [[u8; 4]; 2]) -> Vec<u8> {
    let tag = |id: u16, p: [u8; 4]| {
        let mut body = id.to_le_bytes().to_vec();
        body.extend([5, 1, 0, 1, 0]);
        body.extend(zlib([p[3], p[0], p[1], p[2]]));
        Tag::new(code::DEFINE_BITS_LOSSLESS2, body)
    };
    let export = Tag::new(code::EXPORT_ASSETS, b"\x01\x00\x04\x00images_2\0".to_vec());
    common::swf(vec![tag(2, pixels[0]), tag(4, pixels[1]), export])
}

#[test]
fn filtered_exit_codes_distinguish_rebinding_from_rdf_spelling() {
    let dir = TempDir::new("cli-binding-rdf");
    let root = dir.path();
    let file = |asset, title| {
        let xml = format!("<rdf:RDF><dc:title>{title}</dc:title></rdf:RDF>\0");
        common::swf(vec![
            asset,
            Tag::new(code::EXPORT_ASSETS, b"\x01\0\x05\0Logo\0".to_vec()),
            Tag::new(code::METADATA, xml.into_bytes()),
        ])
    };
    let binary = Tag::new(code::DEFINE_BINARY_DATA, vec![5, 0, 0, 0, 0, 0, 42]);
    let mut image = vec![5, 0, 5, 1, 0, 1, 0];
    image.extend(zlib([255, 0, 0, 0]));
    let bitmap = Tag::new(code::DEFINE_BITS_LOSSLESS2, image);
    common::write(root, "old.swf", &file(binary, "A &amp; B"));
    common::write(root, "new.swf", &file(bitmap, "<![CDATA[A & B]]>"));
    let run = |kind| diff(root, &["old.swf", "new.swf", kind, "--exit-code", "--format=json"]);
    let swf = run("--kinds=swf");
    assert_eq!(swf.code, 0, "{swf:?}");
    let bindings = run("--kinds=bindings");
    assert_eq!(bindings.code, 1, "{bindings:?}");
    assert!(bindings.out.contains("Logo"), "{bindings:?}");
}

#[test]
fn exit_codes() {
    let dir = TempDir::new("cli-exit");
    let root = dir.path();
    common::write(root, "old.swf", &movie("old"));
    common::write(root, "new.swf", &movie("new"));
    let bad = |payload: &[u8]| common::swf(vec![common::broken_abc(payload)]);
    common::write(root, "bad.swf", &bad(&[0xde, 0xad]));
    common::write(root, "bad2.swf", &bad(&[0, 1, 2]));

    let cases: &[(&str, &[&str], i32)] = &[
        ("identical", &["old.swf", "old.swf", "--exit-code"], 0),
        ("default", &["old.swf", "new.swf"], 0),
        ("exit-code", &["old.swf", "new.swf", "--exit-code"], 1),
        ("changed-plain", &["old.swf", "new.swf"], 0),
        ("bad-input", &["old.swf", "missing.swf", "--exit-code"], 2),
        ("bad-input-plain", &["old.swf", "missing.swf"], 1),
        ("incomplete", &["bad.swf", "bad2.swf", "--exit-code"], 2),
        ("invalid-kind-plain", &["old.swf", "old.swf", "--kinds=nonsense"], 1),
    ];
    for (name, args, code) in cases {
        let run = diff(root, args);
        assert_eq!(run.code, *code, "{name}: {run:?}");
        if *name == "incomplete" {
            assert!(run.err.contains("incomplete"), "{name}: {run:?}");
        }
    }
}

#[test]
fn invalid_options() {
    let dir = TempDir::new("cli-invalid");
    let root = dir.path();
    common::write(root, "old.swf", &movie("old"));

    for option in [
        "--threads=0",
        "--kinds=nonsense",
        "--mode=nonsense",
        "--format=nonsense",
    ] {
        let run = diff(root, &["old.swf", "old.swf", option, "--exit-code"]);
        assert_eq!(run.code, 2, "{option}: {run:?}");
        assert!(!run.err.is_empty(), "{option}: {run:?}");
    }
}

#[test]
fn out_file() {
    let dir = TempDir::new("cli-out");
    let root = dir.path();
    let old = movie("old");
    let new = movie("new");
    common::write(root, "old.swf", &old);
    common::write(root, "new.swf", &new);

    // Either input is refused as the output.
    for input in ["old.swf", "new.swf"] {
        let out = format!("--out={input}");
        let run = diff(root, &["old.swf", "new.swf", out.as_str(), "--exit-code"]);
        assert_eq!(run.code, 2, "{input}: {run:?}");
        assert!(run.err.contains("same file"), "{input}: {run:?}");
    }

    // A hard link aliases the same file under another path.
    match try_hard_link(&root.join("old.swf"), &root.join("link.swf")) {
        LinkOutcome::Created => {
            let run = diff(
                root,
                &["old.swf", "new.swf", "--out=link.swf", "--exit-code"],
            );
            assert_eq!(run.code, 2, "hard-link: {run:?}");
            assert!(run.err.contains("same file"), "hard-link: {run:?}");
        }
        LinkOutcome::Unsupported(err) => {
            eprintln!("skipped hard-link assertion in out_file: {err}");
        }
    }

    // A fresh output is written and the inputs keep their bytes.
    let run = diff(
        root,
        &["old.swf", "new.swf", "--out=diff.txt", "--exit-code"],
    );
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.out.is_empty(), "{run:?}");
    assert!(!std::fs::read(root.join("diff.txt")).unwrap().is_empty());
    assert_eq!(std::fs::read(root.join("old.swf")).unwrap(), old);
    assert_eq!(std::fs::read(root.join("new.swf")).unwrap(), new);
}

#[cfg(unix)]
#[test]
fn out_rejects_non_regular_files_before_opening() {
    let dir = TempDir::new("cli-out-nonregular");
    let root = dir.path();
    common::write(root, "old.swf", &movie("old"));
    common::write(root, "new.swf", &movie("new"));
    for device in ["/dev/null", "/dev/full"] {
        let metadata = match std::fs::metadata(device) {
            Ok(meta) if !meta.is_file() => meta,
            _ => {
                eprintln!("skipped: {device} is not a non-regular device here");
                continue;
            }
        };
        assert!(!metadata.is_file());
        let run = diff(
            root,
            &["old.swf", "new.swf", "--out", device, "--exit-code"],
        );
        assert_eq!(run.code, 2, "{device}: {run:?}");
        assert!(run.err.contains("not a regular file"), "{device}: {run:?}");
        assert!(run.out.is_empty(), "{device}: {run:?}");
    }

    let link = root.join("null-link");
    if let LinkOutcome::Created = try_symlink_file(Path::new("/dev/null"), &link) {
        let run = diff(
            root,
            &["old.swf", "new.swf", "--out=null-link", "--exit-code"],
        );
        assert_eq!(run.code, 2, "null-link: {run:?}");
        assert!(run.err.contains("not a regular file"), "null-link: {run:?}");
    }

    let fifo = root.join("report.fifo");
    match std::process::Command::new("mkfifo").arg(&fifo).status() {
        Ok(status) if status.success() => {
            let run = diff(
                root,
                &["old.swf", "new.swf", "--out=report.fifo", "--exit-code"],
            );
            assert_eq!(run.code, 2, "fifo: {run:?}");
            assert!(run.err.contains("not a regular file"), "fifo: {run:?}");
        }
        _ => eprintln!("skipped: mkfifo unavailable"),
    }
}

#[test]
fn visual_exports_cannot_alias_reports_or_inputs() {
    let dir = TempDir::new("cli-visual-alias");
    let root = dir.path();
    let old = images([[10, 20, 30, 255]; 2]);
    common::write(root, "old.swf", &old);
    common::write(root, "new.swf", &images([[40, 50, 60, 255]; 2]));
    std::fs::create_dir(root.join("vis")).unwrap();
    let png = root.join("vis/images_2.old.png");
    let run = |out| diff(root, &["old.swf", "new.swf", "--export-visuals=vis", "--exit-code", "--out", out]);
    assert_eq!(run("vis/images_2.old.png").code, 2);
    assert!(!png.exists());
    #[cfg(windows)]
    {
        for out in [
            "vis/images_2.old.png.",
            "vis/images_2.old.png ",
            "vis/IMAGES_2.OLD.PNG. ",
        ] {
            let result = run(out);
            assert_eq!(result.code, 2, "{out}: {result:?}");
            assert!(result.err.contains("conflicts with visual"), "{out}: {result:?}");
            assert!(!png.exists(), "{out}: visual PNG should not be created");
            assert!(
                std::fs::read_dir(root.join("vis")).unwrap().next().is_none(),
                "{out}: vis directory should remain empty"
            );
        }
    }
    match try_hard_link(&root.join("old.swf"), &png) {
        LinkOutcome::Created => {
            assert_eq!(run("report.txt").code, 2);
            assert_eq!(std::fs::read(root.join("old.swf")).unwrap(), old);
            // Input collision must be caught before any other visual PNG is written.
            assert!(
                !root.join("vis/images_2.new.png").exists(),
                "no sibling visual PNG should be written when a visual aliases an input"
            );
            let report = root.join("report.txt");
            common::write(root, "report.txt", b"keep");
            match try_hard_link(&report, &root.join("vis/images_2.new.png")) {
                LinkOutcome::Created => {
                    let result = run("report.txt");
                    assert_eq!(result.code, 2, "{result:?}");
                    assert!(
                        result.err.contains("conflicts with visual")
                            || result.err.contains("same file as an input"),
                        "{result:?}"
                    );
                    assert_eq!(std::fs::read(report).unwrap(), b"keep");
                }
                LinkOutcome::Unsupported(err) => {
                    eprintln!("skipped second hard-link assertion: {err}");
                }
            }
        }
        LinkOutcome::Unsupported(err) => {
            eprintln!("skipped hard-link assertions in visual_exports_cannot_alias_reports_or_inputs: {err}");
        }
    }
}

#[test]
fn dangling_report_symlink_cannot_truncate_a_new_visual() {
    let dir = TempDir::new("cli-visual-symlink");
    let root = dir.path();
    common::write(root, "old.swf", &images([[10, 20, 30, 255]; 2]));
    common::write(root, "new.swf", &images([[40, 50, 60, 255]; 2]));
    let png = root.join("vis/images_2.old.png");
    let report = root.join("report.txt");
    if let LinkOutcome::Unsupported(err) = try_symlink_file(&png, &report) {
        eprintln!("skipped: symlink creation unsupported or unprivileged: {err}");
        return;
    }
    let run = diff(root, &["old.swf", "new.swf", "--export-visuals=vis", "--out=report.txt", "--exit-code"]);
    assert_eq!(run.code, 2, "{run:?}");
    assert!(run.err.contains("conflicts with visual"), "{run:?}");
    assert!(std::fs::read(png).unwrap().starts_with(&[137, 80, 78, 71]));
}

#[test]
fn visuals() {
    let dir = TempDir::new("cli-visuals");
    let root = dir.path();
    let old_px = [[10, 20, 30, 255], [70, 80, 90, 255]];
    let new_px = [[40, 50, 60, 255], [100, 110, 120, 255]];
    common::write(root, "old.swf", &images(old_px));
    common::write(root, "new.swf", &images(new_px));

    let run = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--export-visuals",
            "vis",
            "--exit-code",
        ],
    );
    assert_eq!(run.code, 1, "{run:?}");
    let files: Vec<_> = std::fs::read_dir(root.join("vis"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 4, "{files:?}");
    for path in &files {
        let name = path.file_name().unwrap().to_str().unwrap();
        let stem = name
            .strip_suffix(".old.png")
            .or_else(|| name.strip_suffix(".new.png"))
            .unwrap();
        for side in ["old", "new"] {
            assert!(
                files.contains(&path.with_file_name(format!("{stem}.{side}.png"))),
                "{files:?}"
            );
        }
        assert!(std::fs::read(path)
            .unwrap()
            .starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
    }
}

#[test]
fn output_paths_are_validated_before_parsing() {
    let dir = TempDir::new("cli-destination-validation");
    let root = dir.path();
    let malformed = b"this is not a SWF";
    common::write(root, "old.swf", malformed);
    common::write(root, "new.swf", malformed);
    std::fs::create_dir(root.join("directory")).unwrap();
    common::write(root, "existing-file", b"not an export directory");

    let cases: &[(&[&str], &str)] = &[
        (&["--out", ""], "a value is required"),
        (&["--out="], "a value is required"),
        (&["--export-visuals", ""], "a value is required"),
        (&["--export-visuals="], "a value is required"),
        (&["--kinds=scripts", "--export-visuals", ""], "a value is required"),
        (&["--out=directory"], "is a directory"),
        (&["--out=missing/report.diff"], "not an existing directory"),
        (&["--out=missing-parent/report.diff"], "not an existing directory"),
        (&["--export-visuals=existing-file"], "existing file"),
        (&["--export-visuals=existing-file/nested"], "existing file ancestor"),
        (&["--out=vis", "--export-visuals=vis"], "conflicts with export visuals directory"),
        (&["--out=vis", "--export-visuals=vis/nested"], "conflicts with export visuals directory"),
    ];
    for (options, expected) in cases {
        let mut args = vec!["old.swf", "new.swf"];
        args.extend_from_slice(options);
        args.push("--exit-code");
        let run = diff(root, &args);
        assert_eq!(run.code, 2, "{options:?}: {run:?}");
        assert!(run.err.contains(expected), "{options:?}: {run:?}");
    }
    let valid = movie("valid");
    common::write(root, "valid.swf", &valid);
    for (format, expected) in [
        ("stat", "# Summary: 0 added"),
        ("json", "\"schema_version\""),
    ] {
        let run = diff(
            root,
            &["valid.swf", "valid.swf", "--exit-code", &format!("--format={format}")],
        );
        assert_eq!(run.code, 0, "{format}: {run:?}");
        assert!(run.out.contains(expected), "{format}: {run:?}");
    }
    let skipped = diff(
        root,
        &[
            "valid.swf",
            "valid.swf",
            "--kinds=scripts",
            "--export-visuals=existing-file",
            "--exit-code",
            "--format=stat",
        ],
    );
    assert_eq!(skipped.code, 0, "{skipped:?}");
    assert!(
        skipped.err.contains("--export-visuals skipped"),
        "{skipped:?}"
    );
    assert_eq!(
        std::fs::read(root.join("existing-file")).unwrap(),
        b"not an export directory"
    );
}

#[test]
fn filter_does_not_add_global_fields_to_script_only_reports() {
    let dir = TempDir::new("cli-filter");
    let root = dir.path();
    let movie_with_globals = |value: &str, frame_rate: f32, rgb: [u8; 3]| {
        let source = format!("trace(\"{value}\");");
        let bytes = compile(&source, 10, Target::Actions, &[], None)
            .unwrap()
            .actions
            .to_bytes();
        let swf = Swf::new(
            10,
            Rect {
                x_min: 0,
                x_max: 400,
                y_min: 0,
                y_max: 300,
            },
            frame_rate,
            1,
            vec![
                Tag::new(code::SET_BACKGROUND_COLOR, rgb.to_vec()),
                Tag::new(code::DO_ACTION, bytes),
                Tag::new(code::SHOW_FRAME, vec![]),
                Tag::new(code::END, vec![]),
            ],
        );
        swf.save(&SaveOptions {
            compression: Compression::None,
            encrypt: false,
        })
        .unwrap()
    };
    common::write(
        root,
        "old.swf",
        &movie_with_globals("old", 24.0, [0x00, 0x00, 0x00]),
    );
    common::write(
        root,
        "new.swf",
        &movie_with_globals("new_longer_payload", 30.0, [0xff, 0xff, 0xff]),
    );

    for format in ["unified", "stat", "json"] {
        let fmt_arg = format!("--format={format}");

        // Baseline without --filter: global header and SWF fields must appear alongside frame_1.
        let unfiltered = diff(root, &["old.swf", "new.swf", &fmt_arg]);
        assert_eq!(unfiltered.code, 0, "unfiltered {format}: {unfiltered:?}");
        assert!(unfiltered.out.contains("frame_1"), "unfiltered {format}: {unfiltered:?}");
        assert!(
            unfiltered.out.contains("frame rate"),
            "unfiltered {format} must include differing header field: {unfiltered:?}"
        );
        assert!(
            unfiltered.out.contains("background_color"),
            "unfiltered {format} must include differing SWF field: {unfiltered:?}"
        );

        // Filtered to frame_1: script stays, global header and SWF fields are suppressed.
        let filtered = diff(root, &["old.swf", "new.swf", &fmt_arg, "--filter=frame_1"]);
        assert_eq!(filtered.code, 0, "filtered {format}: {filtered:?}");
        assert!(filtered.out.contains("frame_1"), "filtered {format}: {filtered:?}");
        for field in ["frame rate", "Frame rate", "File size", "background_color"] {
            assert!(
                !filtered.out.contains(field),
                "filtered {format} leaked global field {field}: {filtered:?}"
            );
        }

        // Empty --filter="" normalizes to no filter and must NOT silently suppress global diffs.
        let empty_filter = diff(root, &["old.swf", "new.swf", &fmt_arg, "--filter="]);
        assert_eq!(empty_filter.code, 0, "empty filter {format}: {empty_filter:?}");
        assert_eq!(
            empty_filter.out, unfiltered.out,
            "empty --filter must match unfiltered output for {format}"
        );
    }
}

#[test]
fn visual_export_skips_excluded_and_pixel_equal_images() {
    let dir = TempDir::new("cli-visual-skips");
    let root = dir.path();
    common::write(root, "old.swf", &movie("same"));
    common::write(root, "new.swf", &movie("new"));
    let excluded = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--kinds=scripts",
            "--export-visuals=excluded",
            "--exit-code",
        ],
    );
    assert_eq!(excluded.code, 1, "{excluded:?}");
    assert!(excluded.err.contains("--export-visuals skipped"), "{excluded:?}");
    assert!(!root.join("excluded").exists(), "{excluded:?}");
    assert!(!excluded.out.contains("visual_diff:"), "{excluded:?}");

    let pixels = [[10, 20, 30, 255], [70, 80, 90, 255]];
    common::write(root, "old.swf", &images(pixels));
    let mut new = lumen::Swf::parse(&images(pixels)).unwrap();
    new.timeline.tags[0].body.extend_from_slice(&[0, 0]); // same pixels, different bytes
    common::write(
        root,
        "new.swf",
        &new.save(&lumen::SaveOptions {
            compression: lumen::Compression::None,
            encrypt: false,
        })
        .unwrap(),
    );
    let equal = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--format=git",
            "--export-visuals=equal",
            "--exit-code",
        ],
    );
    assert_eq!(equal.code, 1, "{equal:?}");
    assert!(equal.out.contains("pixels: identical"), "{equal:?}");
    assert!(!equal.out.contains("visual_diff:"), "{equal:?}");
    assert!(!root.join("equal").exists(), "{equal:?}");
}

/// An AS2 DoAction movie whose decompiled source is `lines`, one per line.
fn action_movie(lines: &[&str]) -> Vec<u8> {
    let source: String = lines.iter().map(|line| format!("{line};\n")).collect();
    let bytes = compile(&source, 10, Target::Actions, &[], None)
        .unwrap()
        .actions
        .to_bytes();
    common::swf(vec![Tag::new(code::DO_ACTION, bytes)])
}

const GIT_BANNER: &str = "# Virtual SWF diff generated by lumen-swf-cli --format git";
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

#[test]
fn git_format_renders_virtual_files_and_summary() {
    let dir = TempDir::new("cli-git");
    let root = dir.path();
    common::write(
        root,
        "old.swf",
        &images([[10, 20, 30, 255], [70, 80, 90, 255]]),
    );
    common::write(
        root,
        "new.swf",
        &images([[40, 50, 60, 255], [100, 110, 120, 255]]),
    );

    let run = diff(root, &["old.swf", "new.swf", "--format=git", "--exit-code"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.out.starts_with(GIT_BANNER), "{run:?}");
    assert!(
        run.out.contains(
            "# Note: This is a human/viewer-readable projection, NOT a standard `git apply`-compatible git diff."
        ),
        "{run:?}"
    );
    assert!(
        run.out.contains("diff --git a/assets/images/"),
        "{run:?}"
    );
    assert!(run.out.contains("pixels_changed:"), "{run:?}");
    assert!(run.out.contains("\n@@ -"), "{run:?}");
    assert!(
        run.out.contains("# Summary: 0 added, 0 removed, 2 modified"),
        "{run:?}"
    );
    // The projection never pretends to be an applicable patch.
    assert!(!run.out.contains("new file mode"), "{run:?}");
    assert!(!run.out.contains("deleted file mode"), "{run:?}");
    assert!(!run.out.contains("100644"), "{run:?}");
}

#[test]
fn git_format_and_context_flag_write_the_out_file() {
    let dir = TempDir::new("cli-git-out");
    let root = dir.path();
    common::write(
        root,
        "old.swf",
        &action_movie(&["trace(\"a\")", "trace(\"b\")", "trace(\"c\")"]),
    );
    common::write(
        root,
        "new.swf",
        &action_movie(&["trace(\"a\")", "trace(\"X\")", "trace(\"c\")"]),
    );

    let wide = diff(root, &["old.swf", "new.swf", "--format=git", "-U", "3"]);
    let narrow = diff(root, &["old.swf", "new.swf", "--format=git", "-U", "0"]);
    assert_eq!(wide.code, 0, "{wide:?}");
    assert_eq!(narrow.code, 0, "{narrow:?}");
    // Without context the unchanged neighbouring source lines disappear from the hunk.
    assert!(wide.out.contains(" trace(\"a\");"), "{wide:?}");
    assert!(narrow.out.contains("-trace(\"b\");"), "{narrow:?}");
    assert!(!narrow.out.contains(" trace(\"a\");"), "{narrow:?}");
    assert!(!narrow.out.contains(" trace(\"c\");"), "{narrow:?}");
    assert!(narrow.out.lines().count() < wide.out.lines().count(), "{narrow:?}");

    let run = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--format=git",
            "-U",
            "0",
            "--out=report.diff",
            "--exit-code",
        ],
    );
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.out.is_empty(), "{run:?}");
    let report = std::fs::read_to_string(root.join("report.diff")).unwrap();
    assert!(report.starts_with(GIT_BANNER), "{report}");
    assert!(report.contains("# Summary: 0 added, 0 removed, 1 modified"), "{report}");
    assert_eq!(report.matches("\n@@ -").count(), narrow.out.matches("\n@@ -").count());
}

#[test]
fn git_visual_diff_names_written_png_pairs() {
    let dir = TempDir::new("cli-git-visuals");
    let root = dir.path();
    common::write(
        root,
        "old.swf",
        &images([[10, 20, 30, 255], [70, 80, 90, 255]]),
    );
    common::write(
        root,
        "new.swf",
        &images([[40, 50, 60, 255], [100, 110, 120, 255]]),
    );

    let run = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--format=git",
            "--export-visuals",
            "vis",
            "--exit-code",
        ],
    );
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.out.contains("pixels_changed: 1/1 (100.00%)"), "{run:?}");

    let pairs: Vec<(&str, &str)> = run
        .out
        .lines()
        .filter_map(|line| line.strip_prefix("+visual_diff: "))
        .map(|line| line.split_once(" -> ").unwrap())
        .collect();
    assert_eq!(pairs.len(), 2, "{run:?}");
    for (old_png, new_png) in pairs {
        for path in [old_png, new_png] {
            let bytes = std::fs::read(root.join(path)).unwrap();
            assert!(bytes.starts_with(&PNG_SIGNATURE), "{path}");
            // IHDR carries the 1x1 dimensions of the fixture image.
            assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 1, "{path}");
            assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 1, "{path}");
        }
        // Both files the report names exist and are the pair the CLI wrote.
        assert!(root.join(old_png).exists(), "{old_png}");
        assert!(root.join(new_png).exists(), "{new_png}");
    }

    let files: Vec<_> = std::fs::read_dir(root.join("vis"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(files.len(), 4, "{files:?}");
}

#[test]
fn hardlinked_visual_pair_is_refused_before_either_file_is_written() {
    let dir = TempDir::new("cli-visual-hardlink-pair");
    let root = dir.path();
    common::write(root, "old.swf", &images([[10, 20, 30, 255]; 2]));
    common::write(root, "new.swf", &images([[40, 50, 60, 255]; 2]));
    std::fs::create_dir(root.join("vis")).unwrap();
    let old_png = root.join("vis/images_2.old.png");
    let new_png = root.join("vis/images_2.new.png");
    common::write(root, "vis/images_2.old.png", b"pair-shared-content");
    if let LinkOutcome::Unsupported(err) = try_hard_link(&old_png, &new_png) {
        eprintln!("skipped: hard links unsupported on this filesystem/environment: {err}");
        return;
    }

    let run = diff(root, &["old.swf", "new.swf", "--export-visuals=vis", "--exit-code"]);
    assert_eq!(run.code, 2, "{run:?}");
    assert!(run.err.contains("same file"), "{run:?}");
    assert_eq!(std::fs::read(&old_png).unwrap(), b"pair-shared-content");
    assert_eq!(std::fs::read(&new_png).unwrap(), b"pair-shared-content");
    assert_eq!(std::fs::read_dir(root.join("vis")).unwrap().count(), 2);
}

#[test]
fn diff_help_lists_git_export_and_exit_options() {
    let dir = TempDir::new("cli-help");
    let root = dir.path();
    let run = common::cli(root, &["diff", "--help"]);
    assert_eq!(run.code, 0, "{run:?}");
    for needle in [
        "--format",
        "git",
        "--export-visuals",
        "--exit-code",
        "--context",
        "-U",
    ] {
        assert!(run.out.contains(needle), "{needle} missing: {run:?}");
    }

    let top = common::cli(root, &["--help"]);
    assert_eq!(top.code, 0, "{top:?}");
    assert!(top.out.contains("diff"), "{top:?}");
}

#[test]
fn diff_help_documents_every_option_and_filter_glob_examples() {
    let dir = TempDir::new("cli-help-options");
    let root = dir.path();
    let run = common::cli(root, &["diff", "--help"]);
    assert_eq!(run.code, 0, "{run:?}");
    for needle in [
        "--kinds", "--filter", "--mode", "--context", "-U", "--summary-limit",
        "--format", "--export-visuals", "--out", "-o", "--threads", "--exit-code",
        "com.example.*", "com.example.ui.?elp", "prefix", "run of characters", "one character",
        "incomplete diagnostics",
    ] {
        assert!(run.out.contains(needle), "missing help text: {needle}: {run:?}");
    }
}

#[test]
fn diff_filter_glob_is_prefix_or_single_character_match() {
    let dir = TempDir::new("cli-filter-glob");
    let root = dir.path();
    fn abc_movie(class: &str) -> Vec<u8> {
        let mut abc = Abc::empty();
        let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let cls_qname = pool::qname(&mut abc, package, class);
        let run_qname = pool::qname(&mut abc, package, "run");
        let run_str = pool::str_id(&mut abc, "run");
        for idx in 0..4 {
            let is_run = idx == 3;
            abc.methods.push(MethodInfo {
                param_types: vec![],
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
                max_regs: 4,
                init_scope_depth: 0,
                max_scope_depth: 2,
                code: if is_run { vec![0x24, 1, 0x48] } else { vec![0x47] },
                exceptions: vec![],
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
                data: TraitData::Method { disp_id: 0, method: 3 },
                metadata: vec![],
            }],
        });
        abc.scripts.push(Script {
            init: 0,
            traits: vec![Trait {
                name: cls_qname,
                attrs: 0,
                data: TraitData::Class { slot_id: 0, class: 0 },
                metadata: vec![],
            }],
        });
        let mut bytes = vec![0, 0, 0, 0, 0];
        bytes.extend(abc.to_bytes());
        common::swf(vec![Tag::new(code::DO_ABC2, bytes)])
    }
    let old = abc_movie("Demo");
    let new = abc_movie("DemoChanged");
    common::write(root, "old.swf", &old);
    common::write(root, "new.swf", &new);

    let run = |pattern: &str| diff(root, &["old.swf", "new.swf", "--filter", pattern, "--exit-code", "--format=json"]);
    assert_eq!(run("demo.D").code, 1, "prefix should match both class names");
    assert_eq!(run("demo.D*").code, 1, "star should match both class names");
    assert_eq!(run("demo.D?mo").code, 1, "question should match one character");
    assert_eq!(run("demo.D?moChanged").code, 1, "question should match one character");
    assert_eq!(run("demo.D?moChanged?").code, 0, "trailing ? must require an extra character");
    assert_eq!(run("demo.D*m*").code, 1, "star and middle literal should match");
}

#[test]
fn diff_broken_pipe_is_clean_and_exit_code_flag_does_not_mask_runtime_errors() {
    let dir = TempDir::new("cli-pipe");
    let root = dir.path();
    common::write(root, "old.swf", &movie("old"));
    common::write(root, "new.swf", &movie("new"));
    let plain = diff(root, &["old.swf", "missing.swf"]);
    assert_eq!(plain.code, 1, "{plain:?}");
    let flagged = diff(root, &["old.swf", "missing.swf", "--exit-code"]);
    assert_eq!(flagged.code, 2, "{flagged:?}");
    // Use a report large enough to exceed a pipe buffer so closing the reader deterministically
    // triggers the broken-pipe path rather than letting the write finish into pipe buffering.
    let old_lines: Vec<String> = (0..600).map(|i| format!("trace(\"old {i} {}\");", "x".repeat(32))).collect();
    let new_lines: Vec<String> = (0..600).map(|i| format!("trace(\"new {i} {}\");", "x".repeat(32))).collect();
    let old_refs: Vec<&str> = old_lines.iter().map(String::as_str).collect();
    let new_refs: Vec<&str> = new_lines.iter().map(String::as_str).collect();
    common::write(root, "pipe-old.swf", &action_movie(&old_refs));
    common::write(root, "pipe-new.swf", &action_movie(&new_refs));
    // `head`-style early closing is a successful stream end, not a diff verdict.
    for format in ["json", "unified", "stat", "git"] {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_lumen-swf-cli"))
            .current_dir(root)
            .args(["diff", "pipe-old.swf", "pipe-new.swf", "--format", format])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut byte = [0u8; 1];
        let _ = std::io::Read::read(&mut stdout, &mut byte);
        drop(stdout);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "early pipe close ({format}): {output:?}");
        assert!(output.stderr.is_empty(), "early pipe close ({format}): {output:?}");
    }
}

fn lossless_image(id: u16, p: [u8; 4]) -> Tag {
    let mut body = id.to_le_bytes().to_vec();
    body.extend([5, 1, 0, 1, 0]);
    body.extend(zlib([p[3], p[0], p[1], p[2]]));
    Tag::new(code::DEFINE_BITS_LOSSLESS2, body)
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

fn expected_pixel_png(pixel: [u8; 4]) -> Vec<u8> {
    let other = [pixel[0].wrapping_add(1), pixel[1], pixel[2], 255];
    let old = lumen::Swf::parse(&common::swf(vec![lossless_image(1, pixel)])).unwrap();
    let new = lumen::Swf::parse(&common::swf(vec![lossless_image(1, other)])).unwrap();
    let report = lumen::diff::diff_swfs(&old, &new, &lumen::diff::DiffOptions::default()).unwrap();
    let visuals = lumen::diff::render_visual_diffs(&old, &new, &report);
    assert_eq!(visuals.len(), 1);
    visuals.into_iter().next().unwrap().old_png
}

#[test]
fn colliding_ordinal_export_names_preserve_distinct_visual_pairs() {
    let dir = TempDir::new("cli-visual-ordinal-collision");
    let root = dir.path();
    let old_pixels = [[10, 20, 30, 255], [40, 50, 60, 255], [70, 80, 90, 255]];
    let new_pixels = [
        [110, 120, 130, 255],
        [140, 150, 160, 255],
        [170, 180, 190, 255],
    ];
    let exports = [(2, "Pic"), (4, "Pic"), (6, "Pic #2")];
    let build = |pixels: [[u8; 4]; 3]| {
        common::swf(vec![
            lossless_image(2, pixels[0]),
            lossless_image(4, pixels[1]),
            lossless_image(6, pixels[2]),
            export_assets(&exports),
        ])
    };
    common::write(root, "old.swf", &build(old_pixels));
    common::write(root, "new.swf", &build(new_pixels));

    let run = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--format=git",
            "--export-visuals=vis",
            "--exit-code",
        ],
    );
    assert_eq!(run.code, 1, "{run:?}");

    let files: Vec<_> = std::fs::read_dir(root.join("vis"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(files.len(), 6, "{files:?}");

    let mut blocks: Vec<Vec<&str>> = Vec::new();
    for line in run.out.lines() {
        if line.starts_with("diff --git ") {
            blocks.push(vec![line]);
        } else if let Some(block) = blocks.last_mut() {
            block.push(line);
        }
    }
    assert_eq!(blocks.len(), 3, "{run:?}");

    let mut by_id = std::collections::BTreeMap::<u16, (&str, &str)>::new();
    let mut seen_paths = std::collections::BTreeSet::<&str>::new();
    for block in &blocks {
        let id = block
            .iter()
            .find_map(|line| line.strip_prefix(" id: "))
            .expect("missing id line in git block")
            .parse::<u16>()
            .unwrap();
        let (old_png, new_png) = block
            .iter()
            .find_map(|line| line.strip_prefix("+visual_diff: "))
            .expect("missing visual_diff line in git block")
            .split_once(" -> ")
            .unwrap();
        assert!(seen_paths.insert(old_png), "duplicate old PNG path {old_png}");
        assert!(seen_paths.insert(new_png), "duplicate new PNG path {new_png}");
        assert!(
            by_id.insert(id, (old_png, new_png)).is_none(),
            "duplicate block for id {id}"
        );
    }
    assert_eq!(by_id.keys().copied().collect::<Vec<_>>(), [2, 4, 6]);
    assert_eq!(seen_paths.len(), 6);

    for (index, id) in [2u16, 4, 6].into_iter().enumerate() {
        let (old_png, new_png) = by_id[&id];
        assert_eq!(
            std::fs::read(root.join(old_png)).unwrap(),
            expected_pixel_png(old_pixels[index]),
            "old PNG mismatch for id {id} ({old_png})"
        );
        assert_eq!(
            std::fs::read(root.join(new_png)).unwrap(),
            expected_pixel_png(new_pixels[index]),
            "new PNG mismatch for id {id} ({new_png})"
        );
    }
}

#[test]
fn write_only_existing_visual_does_not_fail_report_output() {
    let dir = TempDir::new("cli-write-only-visual");
    let root = dir.path();
    common::write(root, "old.swf", &images([[10, 20, 30, 255]; 2]));
    common::write(root, "new.swf", &images([[40, 50, 60, 255]; 2]));
    std::fs::create_dir(root.join("vis")).unwrap();
    let png = root.join("vis/images_2.old.png");
    common::write(root, "vis/images_2.old.png", b"stale");

    #[cfg(unix)]
    let guard = {
        use std::os::unix::fs::PermissionsExt;
        struct RestoreMode(std::path::PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o600));
            }
        }
        std::fs::set_permissions(&png, std::fs::Permissions::from_mode(0o200)).unwrap();
        let guard = RestoreMode(png.clone());
        if std::fs::File::open(&png).is_ok() {
            eprintln!("skipped: write-only mode 0200 is still readable (e.g. running as root)");
            drop(guard);
            return;
        }
        guard
    };

    #[cfg(windows)]
    let guard = {
        struct RestoreAcl(std::path::PathBuf);
        impl Drop for RestoreAcl {
            fn drop(&mut self) {
                let _ = std::process::Command::new("icacls")
                    .arg(&self.0)
                    .args(["/remove:d", "*S-1-1-0"])
                    .output();
            }
        }
        let output = match std::process::Command::new("icacls")
            .arg(&png)
            .args(["/deny", "*S-1-1-0:(RD)"])
            .output()
        {
            Ok(output) => output,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                eprintln!("skipped: icacls tool unavailable: {err}");
                return;
            }
            Err(err) => panic!("unexpected icacls launch failure: {err}"),
        };
        assert!(
            output.status.success(),
            "icacls /deny failed: {:?} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let guard = RestoreAcl(png.clone());
        assert!(
            std::fs::File::open(&png).is_err(),
            "expected write-only visual to reject read-only open"
        );
        guard
    };

    let run = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--export-visuals=vis",
            "--out=report.txt",
            "--exit-code",
        ],
    );
    assert_eq!(run.code, 1, "{run:?}");
    assert!(!std::fs::read(root.join("report.txt")).unwrap().is_empty());

    drop(guard);
    assert!(
        std::fs::read(&png).unwrap().starts_with(&PNG_SIGNATURE),
        "expected overwritten visual PNG to start with PNG signature"
    );
}

#[cfg(unix)]
#[test]
fn git_visual_diff_preserves_backslashes_in_unix_export_dir() {
    let dir = TempDir::new("cli-git-unix-backslash");
    let root = dir.path();
    common::write(
        root,
        "old.swf",
        &images([[10, 20, 30, 255], [70, 80, 90, 255]]),
    );
    common::write(
        root,
        "new.swf",
        &images([[40, 50, 60, 255], [100, 110, 120, 255]]),
    );

    let run = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--format=git",
            r"--export-visuals=out\vis",
            "--exit-code",
        ],
    );
    assert_eq!(run.code, 1, "{run:?}");

    let pairs: Vec<(&str, &str)> = run
        .out
        .lines()
        .filter_map(|line| line.strip_prefix("+visual_diff: "))
        .map(|line| line.split_once(" -> ").unwrap())
        .collect();
    assert_eq!(pairs.len(), 2, "{run:?}");
    for (old_png, new_png) in pairs {
        for path in [old_png, new_png] {
            assert!(
                path.starts_with(r"out\vis/"),
                "expected Unix backslash dir to be preserved: {path}"
            );
            let bytes = std::fs::read(root.join(path)).unwrap();
            assert!(bytes.starts_with(&PNG_SIGNATURE), "{path}");
        }
    }
    assert!(
        !root.join("out").exists(),
        "backslash should be part of the directory name, not a nested path separator"
    );
}

#[test]
fn export_visuals_ancestor_file_and_out_dir_conflicts_fail_with_no_side_effects() {
    let dir = TempDir::new("cli-dest-conflicts");
    let root = dir.path();
    common::write(root, "same.swf", &movie("same"));
    common::write(root, "old_img.swf", &images([[10, 20, 30, 255]; 2]));
    common::write(root, "new_img.swf", &images([[40, 50, 60, 255]; 2]));
    common::write(root, "blocker", b"regular file");

    // Even with zero changed images, --export-visuals under a regular file or colliding with
    // --out must fail before writing anything.
    for args in [
        &["same.swf", "same.swf", "--export-visuals=blocker/vis", "--exit-code"][..],
        &["same.swf", "same.swf", "--out=vis", "--export-visuals=vis", "--exit-code"][..],
        &["same.swf", "same.swf", "--out=vis", "--export-visuals=vis/sub", "--exit-code"][..],
        &["old_img.swf", "new_img.swf", "--out=vis", "--export-visuals=vis", "--exit-code"][..],
    ] {
        let run = diff(root, args);
        assert_eq!(run.code, 2, "{args:?}: {run:?}");
        assert!(!root.join("vis").exists(), "{args:?}: vis must not be created");
    }
    assert_eq!(std::fs::read(root.join("blocker")).unwrap(), b"regular file");
}

#[test]
fn unicode_case_colliding_visual_exports_get_distinct_png_pairs() {
    let dir = TempDir::new("cli-unicode-visual-collision");
    let root = dir.path();
    let old_pixels = [[10, 20, 30, 255], [40, 50, 60, 255]];
    let new_pixels = [[110, 120, 130, 255], [140, 150, 160, 255]];
    let build = |pixels: [[u8; 4]; 2]| {
        common::swf(vec![
            lossless_image(2, pixels[0]),
            lossless_image(4, pixels[1]),
            export_assets(&[(2, "Ä"), (4, "ä")]),
        ])
    };
    common::write(root, "old.swf", &build(old_pixels));
    common::write(root, "new.swf", &build(new_pixels));

    let run = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--format=git",
            "--export-visuals=vis",
            "--exit-code",
        ],
    );
    assert_eq!(run.code, 1, "{run:?}");

    let files: Vec<_> = std::fs::read_dir(root.join("vis"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(files.len(), 4, "expected 4 distinct PNGs for Ä and ä: {files:?}");

    #[cfg(any(windows, target_os = "macos"))]
    {
        std::fs::create_dir(root.join("vis_conflict")).unwrap();
        let conflict = diff(
            root,
            &[
                "old.swf",
                "new.swf",
                "--export-visuals=vis_conflict",
                "--out=vis_conflict/_u00e4_.old.png",
                "--exit-code",
            ],
        );
        assert_eq!(conflict.code, 2, "{conflict:?}");
        assert!(conflict.err.contains("conflicts with visual"), "{conflict:?}");
        assert!(
            std::fs::read_dir(root.join("vis_conflict")).unwrap().next().is_none(),
            "no visual PNG should be written when --out aliases a visual output"
        );
    }
}

#[test]
fn git_visual_diff_quotes_dir_containing_arrow_separator() {
    let dir = TempDir::new("cli-git-arrow-dir");
    let root = dir.path();
    common::write(root, "old.swf", &images([[10, 20, 30, 255]; 2]));
    common::write(root, "new.swf", &images([[40, 50, 60, 255]; 2]));

    // On Windows `>` is illegal in filenames; use a leading-space dir name to exercise C-style
    // quoting on Windows while testing a literal ` -> ` separator directory on Unix.
    #[cfg(not(windows))]
    let export_dir = "out -> v2";
    #[cfg(windows)]
    let export_dir = " vis";

    let run = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--format=git",
            "--export-visuals",
            export_dir,
            "--exit-code",
        ],
    );
    assert_eq!(run.code, 1, "{run:?}");
    let expected = format!(
        "+visual_diff: \"{export_dir}/images_2.old.png\" -> \"{export_dir}/images_2.new.png\""
    );
    assert!(run.out.contains(&expected), "expected {expected} in {run:?}");
    assert!(root.join(format!("{export_dir}/images_2.old.png")).exists());
    assert!(root.join(format!("{export_dir}/images_2.new.png")).exists());
}

#[test]
fn single_thread_mode_runs_serial_diff_and_visual_export_cleanly() {
    let dir = TempDir::new("cli-threads-1");
    let root = dir.path();
    common::write(root, "old.swf", &images([[10, 20, 30, 255], [70, 80, 90, 255]]));
    common::write(root, "new.swf", &images([[40, 50, 60, 255], [100, 110, 120, 255]]));

    let run = diff(
        root,
        &[
            "old.swf",
            "new.swf",
            "--threads=1",
            "--format=git",
            "--export-visuals=vis",
            "--exit-code",
        ],
    );
    assert_eq!(run.code, 1, "{run:?}");
    assert_eq!(std::fs::read_dir(root.join("vis")).unwrap().count(), 4);

    common::write(root, "old_s.swf", &movie("alpha"));
    common::write(root, "new_s.swf", &movie("beta"));
    let script_run = diff(root, &["old_s.swf", "new_s.swf", "--threads=1", "--exit-code"]);
    assert_eq!(script_run.code, 1, "{script_run:?}");
    assert!(script_run.out.contains("frame_1"), "{script_run:?}");
}
