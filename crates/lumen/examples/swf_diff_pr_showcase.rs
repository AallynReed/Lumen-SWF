//! End-to-end showcase of the SWF diff library API and the lumen-swf-cli diff command.
//!
//! It demonstrates:
//! - the `lumen::diff` library API (report, semantic summary, four renderers, pooled diff);
//! - representative change sections: SWF header, SWF metadata, bindings, binary assets,
//!   image pixels, AS2 action scripts and AS3 class/method bodies;
//! - the `lumen-swf-cli diff` command with every documented option, exit code and
//!   visual/image output.
//!
//! All generated SWFs and reports stay in a unique directory under `std::env::temp_dir()`
//! and are removed when the example exits.
//!
//! Run with:
//!   cargo run --locked -p lumen --example swf_diff_pr_showcase

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lumen::abc::{
    ns_kind, pool, Abc, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData,
};
use lumen::action::compile::{compile, Target};
use lumen::diff::{
    diff_swfs, diff_swfs_with_pool, write_git, write_json, write_stat, write_unified,
    AbcMetaChange, AssetChange, DiffOptions, RenderOptions, ScriptChange, JSON_SCHEMA_VERSION,
};
use lumen::export::Kind;
use lumen::tags::code;
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf, Tag};

/// Unique scratch directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "lumen-swf-diff-showcase-{label}-{}",
            std::process::id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn save(swf: &Swf) -> Vec<u8> {
    swf.save(&SaveOptions {
        compression: Compression::None,
        encrypt: false,
    })
    .expect("fixture SWF saves")
}

fn parse(bytes: &[u8]) -> Swf {
    Swf::parse(bytes).expect("fixture SWF parses")
}

fn movie(version: u8, rate: f32, tags: Vec<Tag>) -> Swf {
    let mut tags = tags;
    tags.extend([
        Tag::new(code::SHOW_FRAME, vec![]),
        Tag::new(code::END, vec![]),
    ]);
    parse(&save(&Swf::new(
        version,
        Rect {
            x_min: 0,
            x_max: 800,
            y_min: 0,
            y_max: 600,
        },
        rate,
        1,
        tags,
    )))
}

fn binary(id: u16, data: &[u8]) -> Tag {
    let mut body = id.to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend_from_slice(data);
    Tag::new(code::DEFINE_BINARY_DATA, body)
}

fn export_entries(entries: &[(u16, &str)]) -> Tag {
    let mut body = (entries.len() as u16).to_le_bytes().to_vec();
    for (id, name) in entries {
        body.extend(id.to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        body.push(0);
    }
    Tag::new(code::EXPORT_ASSETS, body)
}

/// Minimal RDF METADATA tag used by the SWF metadata section.
fn rdf_metadata(date: &str) -> Vec<u8> {
    let mut xml = format!(
        "<rdf:RDF><rdf:Description><dc:date>{date}</dc:date></rdf:Description></rdf:RDF>"
    )
    .into_bytes();
    xml.push(0);
    xml
}

/// One stored-block zlib stream containing four premultiplied ARGB bytes.
fn zlib_stored(data: [u8; 4]) -> Vec<u8> {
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

/// 1x1 lossless bitmap; `pixel` is `[R, G, B, A]`.
fn lossless_image(id: u16, pixel: [u8; 4]) -> Tag {
    let mut body = id.to_le_bytes().to_vec();
    body.extend([5, 1, 0, 1, 0]);
    body.extend(zlib_stored([pixel[3], pixel[0], pixel[1], pixel[2]]));
    Tag::new(code::DEFINE_BITS_LOSSLESS2, body)
}

/// Compile an AS2 `trace(...)` action block.
fn action_block(text: &str) -> Vec<u8> {
    compile(text, 10, Target::Actions, &[], None)
        .expect("AS2 fixture compiles")
        .actions
        .to_bytes()
}

/// DefineFontName pointing at a character never defined on either side; the diff reports
/// this as a transparent orphan-companion warning while keeping the comparison complete.
fn orphan_font_name(font: u16, name: &str) -> Tag {
    let mut body = font.to_le_bytes().to_vec();
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.push(0); // empty copyright
    Tag::new(code::DEFINE_FONT_NAME, body)
}

/// Valid no-method class ABC used to exercise the DoABC2 container metadata entry point.
fn entry_abc_tag(package: &str, class: &str, container_name: &str) -> Tag {
    let mut abc = Abc::empty();
    let package_ns = pool::ns(&mut abc, ns_kind::PACKAGE, package);
    let class_qname = pool::qname(&mut abc, package_ns, class);
    for idx in 0..3 {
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
            method: idx,
            max_stack: 4,
            max_regs: 4,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code: vec![0x47],
            exceptions: vec![],
            traits: vec![],
        });
    }
    abc.instances.push(Instance {
        name: class_qname,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit: 2,
        traits: vec![],
    });
    abc.classes.push(Class {
        cinit: 1,
        traits: vec![],
    });
    abc.scripts.push(Script {
        init: 0,
        traits: vec![Trait {
            name: class_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    let mut payload = 0u32.to_le_bytes().to_vec();
    payload.extend_from_slice(container_name.as_bytes());
    payload.push(0);
    payload.extend_from_slice(&abc.to_bytes());
    Tag::new(code::DO_ABC2, payload)
}

/// A small one-class ABC with a `run` method; changing `body` changes the semantic AS3 body.
fn abc_tag(class_name: &str, body: &[u8], flags: u32, container_name: &str) -> Tag {
    let mut abc = Abc::empty();
    let package = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let class_qname = pool::qname(&mut abc, package, class_name);
    let run_qname = pool::qname(&mut abc, package, "run");
    let run_string = pool::str_id(&mut abc, "run");
    for idx in 0..4 {
        let is_run = idx == 3;
        abc.methods.push(MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: if is_run { run_string } else { 0 },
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
            code: if is_run { body.to_vec() } else { vec![0x47] },
            exceptions: vec![],
            traits: vec![],
        });
    }
    abc.instances.push(Instance {
        name: class_qname,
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
            name: class_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    let mut payload = flags.to_le_bytes().to_vec();
    payload.extend_from_slice(container_name.as_bytes());
    payload.push(0);
    payload.extend(abc.to_bytes());
    Tag::new(code::DO_ABC2, payload)
}

fn combined_pair(old: bool) -> Swf {
    let pixel = if old { [10, 20, 30, 255] } else { [80, 90, 100, 255] };
    let asset_name = if old { "LegacyAsset" } else { "ModernAsset" };
    let date = if old { "2026-11-09" } else { "2026-12-04" };
    let action = if old { "trace(\"old as2\");" } else { "trace(\"new as2\");" };
    let body = if old { [0x24, 1, 0x48] } else { [0x24, 2, 0x48] };
    let mut tags = vec![
        binary(3, if old { b"old bytes" } else { b"new bytes" }),
        lossless_image(2, pixel),
        export_entries(&[(2, "Logo"), (3, asset_name)]),
        Tag::new(code::METADATA, rdf_metadata(date)),
        Tag::new(code::DO_ACTION, action_block(action)),
        // `demo` exercises container metadata (flags); `meta` exercises the entry point.
        abc_tag("Demo", &body, if old { 0 } else { 1 }, "demo"),
        entry_abc_tag(
            "meta",
            if old { "LegacyEntry" } else { "ModernEntry" },
            "meta",
        ),
    ];
    if old {
        // Orphan companion (no font 40 definition): report.warnings must stay transparent.
        tags.push(orphan_font_name(40, "Ghost"));
    }
    movie(
        if old { 10 } else { 11 },
        if old { 24.0 } else { 30.0 },
        tags,
    )
}

/// Corrupt DoABC2 fixture pair: both sides fail to parse, so the diff is incomplete.
fn broken_abc_pair() -> (Swf, Swf) {
    let tag = |payload: &[u8]| {
        let mut body = 1u32.to_le_bytes().to_vec();
        body.extend_from_slice(b"broken");
        body.push(0);
        body.extend_from_slice(payload);
        Tag::new(code::DO_ABC2, body)
    };
    (
        movie(10, 24.0, vec![tag(b"\xde\xad\xbe\xef")]),
        movie(10, 24.0, vec![tag(b"\x00\x01\x02\x03")]),
    )
}

fn preview(label: &str, text: &str, lines: usize) {
    println!("\n--- {label} (first {lines} lines) ---");
    for line in text.lines().take(lines) {
        println!("{line}");
    }
    let total = text.lines().count();
    if total > lines {
        println!("... ({total} lines total)");
    }
}

fn find_cli() -> PathBuf {
    if let Some(path) = std::env::var_os("LUMEN_SWF_CLI") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current example executable path");
    let candidates = [
        exe.parent().and_then(|p| p.parent()).map(|p| p.join("lumen-swf-cli.exe")),
        exe.parent().and_then(|p| p.parent()).map(|p| p.join("lumen-swf-cli")),
        Some(PathBuf::from("target/debug/lumen-swf-cli.exe")),
        Some(PathBuf::from("target/debug/lumen-swf-cli")),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|p| p.is_file())
        .expect("build lumen-cli first, or set LUMEN_SWF_CLI")
}

fn cli_run(cli: &Path, cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(cli)
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run lumen-swf-cli")
}

fn show_cli(label: &str, cli: &Path, cwd: &Path, args: &[&str], lines: usize) -> std::process::Output {
    println!("\n=== CLI: {label} ===");
    println!("$ lumen-swf-cli {}", args.join(" "));
    let output = cli_run(cli, cwd, args);
    println!("exit: {}", output.status.code().unwrap_or(-1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    preview("stdout", &stdout, lines);
    if !stderr.trim().is_empty() {
        println!("stderr: {}", stderr.trim());
    }
    output
}

fn json_summary(bytes: &[u8]) -> (u64, serde_json::Value) {
    let value: serde_json::Value = serde_json::from_slice(bytes).expect("valid report JSON");
    let schema = value["schema_version"].as_u64().expect("schema_version");
    (schema, value)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let old = combined_pair(true);
    let new = combined_pair(false);
    let opts = DiffOptions::default();
    let report = diff_swfs(&old, &new, &opts)?;

    println!("== library API: diff_swfs ==");
    println!("has_differences: {}", report.has_differences());
    println!("is_complete: {}", report.is_complete());
    println!("summary: {:?}", report.summary);
    println!(
        "sections: header={} swf={} bindings={} abc={} assets={} scripts={} warnings={} incomplete={}",
        report.header.len(),
        report.swf.len(),
        report.bindings.len(),
        report.abc.len(),
        report.assets.len(),
        report.scripts.len(),
        report.warnings.len(),
        report.incomplete.len()
    );

    // Representative change categories: SWF header + metadata + bindings + resources + scripts.
    assert!(report.header.iter().any(|f| f.field == "version" && f.old == "10" && f.new == "11"));
    assert!(report.swf.iter().any(|f| f.field.contains("metadata.dc:date")));
    assert!(!report.bindings.is_empty(), "binding change should be visible");
    assert!(!report.abc.is_empty(), "ABC container metadata change should be visible");
    assert!(report.assets.iter().any(|a| a.kind == Kind::Images && a.key == "Logo"));
    assert!(report
        .assets
        .iter()
        .any(|a| matches!(a.change, AssetChange::Modified { .. })));
    assert!(report.scripts.iter().any(|s| s.key == "demo.Demo"));
    assert!(report.scripts.iter().any(|s| matches!(s.change, ScriptChange::Modified { .. })));
    // ABC metadata: container flags on `demo`, entry point on `meta`.
    assert_eq!(report.abc.len(), 2, "abc metadata: {:#?}", report.abc);
    let demo_abc = report
        .abc
        .iter()
        .find(|a| a.location == "demo")
        .expect("demo ABC metadata diff");
    let AbcMetaChange::Modified { details: demo_details } = &demo_abc.change else {
        panic!("expected Modified demo ABC: {demo_abc:#?}");
    };
    assert!(
        demo_details
            .iter()
            .any(|d| d.field == "flags" && d.old == "none" && d.new == "LazyInitialize"),
        "flags diff: {demo_details:#?}"
    );
    let meta_abc = report
        .abc
        .iter()
        .find(|a| a.location == "meta")
        .expect("meta ABC metadata diff");
    let AbcMetaChange::Modified { details: meta_details } = &meta_abc.change else {
        panic!("expected Modified meta ABC: {meta_abc:#?}");
    };
    assert!(
        meta_details
            .iter()
            .any(|d| d.field == "entry_point"
                && d.old.contains("LegacyEntry")
                && d.new.contains("ModernEntry")),
        "entry point diff: {meta_details:#?}"
    );
    // Transparent warning: orphan companion does not make the comparison incomplete.
    assert!(report.is_complete());
    assert_eq!(report.warnings.len(), 1, "warnings: {:#?}", report.warnings);
    assert!(
        report.warnings[0].starts_with("old companion DefineFontName"),
        "warning: {}",
        report.warnings[0]
    );
    assert!(
        report.warnings[0].contains("character 40"),
        "warning: {}",
        report.warnings[0]
    );

    println!("\n-- ABC metadata details --");
    for abc in &report.abc {
        println!("abc {}: {:?}", abc.location, abc.change);
    }
    println!("\n-- warnings (complete={}) --", report.is_complete());
    for warning in &report.warnings {
        println!("  {warning}");
    }

    println!("\n-- asset/image details --");
    for asset in &report.assets {
        match &asset.change {
            AssetChange::Modified { image, .. } => println!(
                "asset {} [{}]: modified, image_diff={:?}",
                asset.key,
                asset.kind.dir(),
                image
            ),
            other => println!("asset {} [{}]: {:?}", asset.key, asset.kind.dir(), other),
        }
    }
    println!("\n-- script verdicts --");
    for script in &report.scripts {
        println!(
            "script {} [{:?}]: {:?}",
            script.key, script.language, script.change
        );
    }

    println!("\n== semantic summary ==");
    for group in report.semantic_summary(10).groups {
        println!("{} ({})", group.label, group.total);
        for entry in group.entries {
            println!("  {entry}");
        }
    }

    println!("\n== output renderers (library) ==");
    let render = RenderOptions {
        summary_limit: 100,
        old_label: Some("old.swf".into()),
        new_label: Some("new.swf".into()),
        ..RenderOptions::default()
    };
    let mut stat = Vec::new();
    write_stat(&report, &mut stat, &render)?;
    preview("stat", &String::from_utf8_lossy(&stat), 16);

    let mut unified = Vec::new();
    write_unified(&report, &mut unified, &render)?;
    preview("unified", &String::from_utf8_lossy(&unified), 24);

    let mut json = Vec::new();
    write_json(&report, &mut json, &render)?;
    let (schema, value) = json_summary(&json);
    assert_eq!(schema, u64::from(JSON_SCHEMA_VERSION));
    assert_eq!(value["mode"], "semantic");
    assert_eq!(value["include_hunks"], true);
    assert_eq!(value["summary"], serde_json::to_value(&report.summary)?);
    for key in [
        "header",
        "swf",
        "bindings",
        "abc",
        "assets",
        "scripts",
        "warnings",
        "incomplete",
        "semantic_summary",
    ] {
        assert!(value.get(key).is_some(), "library JSON missing section {key}");
    }
    println!(
        "\njson: schema_version={schema}, mode={}, include_hunks={}, keys={}",
        value["mode"], value["include_hunks"], value.as_object().map_or(0, |o| o.len())
    );
    preview("json", &String::from_utf8_lossy(&json), 12);

    let mut git = Vec::new();
    write_git(&report, &mut git, &render)?;
    let git_text = String::from_utf8_lossy(&git);
    assert!(git_text.contains("NOT a standard `git apply`-compatible git diff"));
    assert!(git_text.contains("abc/meta.diff"), "git ABC entry-point block");
    assert!(
        git_text.contains("diagnostics/warnings.diff"),
        "git warning block"
    );
    preview("git projection", &git_text, 24);

    // Pooled API: deterministic with a one-worker or multi-worker BigStackPool.
    let pool = lumen::abc::decomp::BigStackPool::new(2, 32 << 20)?;
    let pooled = diff_swfs_with_pool(&pool, &old, &new, &opts)?;
    assert_eq!(report, pooled, "pooled diff must match serial diff");

    // Incomplete comparison transparency: corrupt ABCs are reported, not read as unchanged.
    let (broken_old, broken_new) = broken_abc_pair();
    let broken_report = diff_swfs(&broken_old, &broken_new, &opts)?;
    assert!(!broken_report.is_complete(), "corrupt ABC pair is incomplete");
    assert!(broken_report.has_differences());
    assert_eq!(broken_report.incomplete.len(), 1, "{:#?}", broken_report.incomplete);
    assert_eq!(broken_report.incomplete[0].side, "both");
    assert_eq!(broken_report.incomplete[0].raw_bytes_differ, Some(true));
    println!(
        "\n== incomplete comparison (complete={}, incomplete={}) ==\n  location={} side={} raw_bytes_differ={:?}",
        broken_report.is_complete(),
        broken_report.incomplete.len(),
        broken_report.incomplete[0].location,
        broken_report.incomplete[0].side,
        broken_report.incomplete[0].raw_bytes_differ
    );

    // CLI demonstration: build both inputs and run all documented option groups.
    let dir = TempDir::new("cli")?;
    std::fs::write(dir.path().join("old.swf"), save(&old))?;
    std::fs::write(dir.path().join("new.swf"), save(&new))?;
    std::fs::write(dir.path().join("broken_old.swf"), save(&broken_old))?;
    std::fs::write(dir.path().join("broken_new.swf"), save(&broken_new))?;
    let cli = find_cli();
    println!("\n== real CLI invocation: {} ==", cli.display());

    // 1. Help output itself.
    show_cli("help (all options and examples)", &cli, dir.path(), &["diff", "--help"], 40);

    // 2. Four output formats, each written with --out and --exit-code.
    for (label, file, args, lines) in [
        (
            "format=unified",
            "cli_unified.txt",
            vec![
                "diff", "old.swf", "new.swf", "--format", "unified", "--context", "2",
                "--out", "cli_unified.txt", "--exit-code",
            ],
            30,
        ),
        (
            "format=stat",
            "cli_stat.txt",
            vec![
                "diff", "old.swf", "new.swf", "--format", "stat", "--summary-limit", "5",
                "--out", "cli_stat.txt", "--exit-code",
            ],
            24,
        ),
        (
            "format=json",
            "cli_report.json",
            vec![
                "diff", "old.swf", "new.swf", "--format", "json",
                "--out", "cli_report.json", "--exit-code",
            ],
            10,
        ),
        (
            "format=git",
            "cli_report.diff",
            vec![
                "diff", "old.swf", "new.swf", "--format", "git",
                "--out", "cli_report.diff", "--exit-code",
            ],
            26,
        ),
    ] {
        let out = show_cli(label, &cli, dir.path(), &args, lines);
        assert_eq!(out.status.code(), Some(1), "{label}");
        assert!(out.stdout.is_empty(), "{label} with --out must keep stdout empty");
        let out_path = dir.path().join(file);
        let bytes = std::fs::read(&out_path)?;
        let text = String::from_utf8_lossy(&bytes);
        preview(&format!("{label} out file {file}"), &text, lines);
        match label {
            "format=unified" => {
                assert!(text.contains("# Summary:"), "unified summary");
                assert!(text.contains("[header]") && text.contains("[scripts]") && text.contains("[warnings]"));
                assert!(text.contains("return 1;") && text.contains("return 2;"));
            }
            "format=stat" => {
                assert!(text.contains("# Summary:"));
                assert!(!text.contains("@@ -"), "stat must omit hunks");
            }
            "format=json" => {
                let (schema, parsed) = json_summary(&bytes);
                assert_eq!(schema, u64::from(JSON_SCHEMA_VERSION));
                assert_eq!(parsed["mode"], "semantic");
                assert_eq!(parsed["include_hunks"], true);
                assert_eq!(parsed["summary"]["added"].as_u64(), Some(2));
                assert_eq!(parsed["summary"]["removed"].as_u64(), Some(2));
                assert_eq!(parsed["summary"]["modified"].as_u64(), Some(8));
                assert_eq!(parsed["summary"]["renamed"].as_u64(), Some(1));
                assert_eq!(parsed["warnings"].as_array().map(Vec::len), Some(1));
                for key in ["header", "swf", "bindings", "abc", "assets", "scripts"] {
                    assert!(parsed.get(key).is_some(), "JSON should expose section {key}");
                }
            }
            "format=git" => {
                assert!(text.contains("NOT a standard `git apply`-compatible git diff"));
                assert!(text.contains("abc/meta.diff"), "git entry-point block");
                assert!(text.contains("diagnostics/warnings.diff"), "git warnings block");
            }
            _ => unreachable!("known format list"),
        }
    }

    // 3. Script modes: auto/as/pcode, including raw p-code mode.
    for mode in ["auto", "as", "pcode"] {
        let out = show_cli(
            &format!("script mode={mode}"),
            &cli,
            dir.path(),
            &["diff", "old.swf", "new.swf", "--mode", mode, "--format", "stat", "--exit-code"],
            16,
        );
        assert_eq!(out.status.code(), Some(1));
    }
    // JSON in p-code mode must report mode=pcode and raw-pcode views with hunks.
    let pcode_json = show_cli(
        "script mode=pcode (JSON envelope and raw-pcode view)",
        &cli,
        dir.path(),
        &["diff", "old.swf", "new.swf", "--mode", "pcode", "--format", "json", "--exit-code"],
        12,
    );
    assert_eq!(pcode_json.status.code(), Some(1));
    let (pcode_schema, pcode_value) = json_summary(&pcode_json.stdout);
    assert_eq!(pcode_schema, u64::from(JSON_SCHEMA_VERSION));
    assert_eq!(pcode_value["mode"], "pcode");
    let pcode_calc = pcode_value["scripts"]
        .as_array()
        .expect("scripts array")
        .iter()
        .find(|script| script["key"] == "demo.Demo")
        .expect("demo.Demo in pcode JSON");
    let pcode_unit = pcode_calc["change"]["units"]
        .as_array()
        .expect("units array")
        .iter()
        .find(|unit| unit["name"] == "static run")
        .expect("static run unit");
    let raw_view = pcode_unit["views"]
        .as_array()
        .expect("views array")
        .iter()
        .find(|view| view["kind"] == "raw-pcode")
        .unwrap_or_else(|| panic!("raw-pcode view missing: {pcode_unit}"));
    assert!(raw_view["hunks"].as_array().is_some_and(|hunks| !hunks.is_empty()));
    println!("pcode JSON: mode={} raw-pcode hunks non-empty: true", pcode_value["mode"]);

    // 4. Filtering: script prefix/glob and asset filter.
    for pattern in ["demo.*", "Logo", "demo.D?mo"] {
        let out = show_cli(
            &format!("filter={pattern}"),
            &cli,
            dir.path(),
            &["diff", "old.swf", "new.swf", "--filter", pattern, "--format", "stat", "--exit-code"],
            16,
        );
        assert_eq!(out.status.code(), Some(1));
    }

    // 5. Category selection and reordered CSV input.
    for kinds in ["images,scripts", "scripts", "bindings,images"] {
        let out = show_cli(
            &format!("kinds={kinds}"),
            &cli,
            dir.path(),
            &["diff", "old.swf", "new.swf", "--kinds", kinds, "--format", "stat", "--exit-code"],
            16,
        );
        assert_eq!(out.status.code(), Some(1));
    }

    // 6. Image export: git format lists actual PNG paths; other formats write PNGs without paths.
    let out = show_cli(
        "visual export with git",
        &cli,
        dir.path(),
        &[
            "diff",
            "old.swf",
            "new.swf",
            "--format",
            "git",
            "--export-visuals",
            "visuals",
            "--exit-code",
        ],
        40,
    );
    assert_eq!(out.status.code(), Some(1));
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    assert!(stdout_text.contains("visual_diff: visuals/Logo.old.png -> visuals/Logo.new.png"));
    let visual_dir = dir.path().join("visuals");
    let mut pngs = Vec::new();
    for entry in std::fs::read_dir(&visual_dir).map_err(|e| format!("reading visuals dir: {e}"))? {
        let entry = entry.map_err(|e| format!("reading visual entry: {e}"))?;
        pngs.push(entry.file_name().to_string_lossy().into_owned());
    }
    pngs.sort();
    println!("exported PNG files: {pngs:?}");
    assert!(pngs.iter().any(|p| p.ends_with(".old.png")));
    assert!(pngs.iter().any(|p| p.ends_with(".new.png")));
    for name in &pngs {
        let bytes = std::fs::read(visual_dir.join(name)).map_err(|e| format!("reading {name}: {e}"))?;
        assert!(
            bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]),
            "{name} is not a PNG ({} bytes)",
            bytes.len()
        );
        println!("  vis/{name}: {} bytes, PNG signature valid", bytes.len());
    }

    // 7. --out file, atomic write, and deterministic multi-thread output.
    let out_json = show_cli(
        "--out report.json",
        &cli,
        dir.path(),
        &[
            "diff",
            "old.swf",
            "new.swf",
            "--format",
            "json",
            "--out",
            "report.json",
            "--exit-code",
        ],
        2,
    );
    assert_eq!(out_json.status.code(), Some(1));
    assert!(out_json.stdout.is_empty());
    let report_bytes = std::fs::read(dir.path().join("report.json"))?;
    let (schema, _) = json_summary(&report_bytes);
    assert_eq!(schema, u64::from(JSON_SCHEMA_VERSION));
    println!("report.json bytes: {}", report_bytes.len());

    let seq = show_cli(
        "--threads 1",
        &cli,
        dir.path(),
        &[
            "diff",
            "old.swf",
            "new.swf",
            "--format",
            "json",
            "--threads",
            "1",
            "--out",
            "thread1.json",
            "--exit-code",
        ],
        2,
    );
    let par = show_cli(
        "--threads 4",
        &cli,
        dir.path(),
        &[
            "diff",
            "old.swf",
            "new.swf",
            "--format",
            "json",
            "--threads",
            "4",
            "--out",
            "thread4.json",
            "--exit-code",
        ],
        2,
    );
    assert_eq!(seq.status.code(), Some(1));
    assert_eq!(par.status.code(), Some(1));
    assert_eq!(
        std::fs::read(dir.path().join("thread1.json"))?,
        std::fs::read(dir.path().join("thread4.json"))?
    );
    println!("thread1.json == thread4.json: true");

    // 8. Global --deobfuscate applies to diff; exit code without --exit-code differs.
    let deobf = show_cli(
        "--deobfuscate diff",
        &cli,
        dir.path(),
        &[
            "--deobfuscate",
            "diff",
            "old.swf",
            "new.swf",
            "--format",
            "stat",
            "--exit-code",
        ],
        14,
    );
    assert_eq!(deobf.status.code(), Some(1));
    let plain_diff = cli_run(&cli, dir.path(), &["diff", "old.swf", "new.swf", "--format", "stat"]);
    assert_eq!(plain_diff.status.code(), Some(0), "diff without --exit-code returns 0 on success");
    println!("\nwithout --exit-code: exit={} (changes present)", plain_diff.status.code().unwrap_or(-1));

    // 9. Error/incomplete exit behavior.
    let missing = cli_run(
        &cli,
        dir.path(),
        &["diff", "old.swf", "does-not-exist.swf", "--exit-code"],
    );
    assert_eq!(missing.status.code(), Some(2), "runtime error with --exit-code");
    println!("missing input with --exit-code: exit=2");

    // Incomplete comparison with --exit-code returns 2 after writing the JSON report.
    let incomplete = show_cli(
        "incomplete comparison (corrupt ABC, --exit-code)",
        &cli,
        dir.path(),
        &[
            "diff",
            "broken_old.swf",
            "broken_new.swf",
            "--format",
            "json",
            "--out",
            "incomplete.json",
            "--exit-code",
        ],
        2,
    );
    assert_eq!(incomplete.status.code(), Some(2), "incomplete comparison exits 2");
    let incomplete_err = String::from_utf8_lossy(&incomplete.stderr);
    assert!(
        incomplete_err.contains("incomplete comparison"),
        "stderr: {incomplete_err}"
    );
    let incomplete_bytes = std::fs::read(dir.path().join("incomplete.json"))?;
    let (incomplete_schema, incomplete_value) = json_summary(&incomplete_bytes);
    assert_eq!(incomplete_schema, u64::from(JSON_SCHEMA_VERSION));
    assert_eq!(incomplete_value["mode"], "semantic");
    let incomplete_entries = incomplete_value["incomplete"]
        .as_array()
        .expect("incomplete array");
    assert_eq!(incomplete_entries.len(), 1);
    assert_eq!(incomplete_entries[0]["side"], "both");
    assert_eq!(incomplete_entries[0]["raw_bytes_differ"], true);
    preview(
        "incomplete.json",
        &String::from_utf8_lossy(&incomplete_bytes),
        14,
    );
    println!("incomplete comparison: exit=2, incomplete array length=1, raw_bytes_differ=true");

    // 10. Broken downstream stdout is a clean stream end (not a diff error).
    let mut child = Command::new(&cli)
        .current_dir(dir.path())
        .args(["diff", "old.swf", "new.swf", "--format", "git"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut first = [0u8; 8];
    use std::io::Read as _;
    let _ = stdout.read(&mut first);
    drop(stdout);
    let status = child.wait()?;
    let mut err = Vec::new();
    let _ = stderr.read_to_end(&mut err);
    assert!(status.success());
    assert!(err.is_empty());
    println!("early pipe close: exit={} stderr=empty", status.code().unwrap_or(-1));

    println!("\n== showcase complete: all assertions passed ==");
    Ok(())
}
