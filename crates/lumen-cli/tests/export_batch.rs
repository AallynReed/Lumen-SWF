//! The `export-batch` production entry: manifest syntax, output layout and validation.

use std::path::{Path, PathBuf};
use std::process::Command;

fn corpus(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../corpus/libsrc/ffdec_lib/testdata/{name}"));
    p.exists().then_some(p)
}

fn cli(root: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_lumen-swf-cli"));
    c.current_dir(root);
    c
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lumen-batch-cli-{tag}-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn export_batch_writes_the_scripts_layout() {
    let (Some(as3), Some(as2)) = (corpus("as3/as3.swf"), corpus("as2/as2.swf")) else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    let root = temp_root("layout");
    let out = root.join("out");
    // One entry with an explicit key, one relative-to-manifest input with the default stem
    // key, and a sibling-nested key that does not overlap the first one's scripts folder.
    std::fs::write(root.join("manifest.txt"), format!("{}\tas3\n{}\n{}\tallowed/other\n", as3.display(), as2.display(), as3.display())).unwrap();
    let run = cli(&root).args(["export-batch", "manifest.txt", out.to_str().unwrap()]).output().unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    for key in ["as3", "as2", "allowed/other"] {
        let scripts = out.join(key).join("scripts");
        assert!(scripts.is_dir(), "{key}: no scripts dir");
        assert!(std::fs::read_dir(&scripts).unwrap().next().is_some(), "{key}: empty scripts dir");
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn export_batch_rejects_bad_keys_before_scheduling() {
    let Some(as3) = corpus("as3/as3.swf") else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    let root = temp_root("validate");
    // (manifest content, the line number the error must name); `C:foo` is drive-relative on
    // Windows only, on other systems it is a plain component.
    let mut cases: Vec<(&str, String, usize)> = vec![
        ("bad-parent.txt", format!("{}\tas3\n{}\t..\n", as3.display(), as3.display()), 2),
        ("bad-dot.txt", format!("{}\t.\n", as3.display()), 1),
        ("bad-nested.txt", format!("{}\ta\n{}\ta/scripts/other\n", as3.display(), as3.display()), 2),
        ("bad-dup.txt", format!("{}\tas3\n{}\tAS3\n", as3.display(), as3.display()), 2),
    ];
    if cfg!(windows) {
        cases.push(("bad-drive.txt", format!("{}\tC:foo\n", as3.display()), 1));
    }
    for (file, manifest, line) in cases {
        std::fs::write(root.join(file), manifest).unwrap();
        let run = cli(&root).args(["export-batch", file, root.join("out").to_str().unwrap()]).output().unwrap();
        assert!(!run.status.success(), "{file}: expected rejection");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains(&format!("line {line}")), "{file}: {stderr}");
    }
    assert!(!root.join("out").exists(), "validation happens before scheduling");
    std::fs::remove_dir_all(&root).ok();
}

/// A manifest saved on Windows: a UTF-8 BOM, CRLF endings, and a relative input with an explicit
/// key on the first line. The BOM belongs to the file, not to that input path, and stripping it
/// must not shift the line numbers the validation errors report.
#[test]
fn export_batch_accepts_a_bom_and_crlf_manifest() {
    let root = temp_root("bom");
    std::fs::write(root.join("bom.swf"), as2_flag_dependent_swf().save(&lumen::SaveOptions { compression: lumen::Compression::None, encrypt: false }).unwrap()).unwrap();
    let out = root.join("out");
    std::fs::write(root.join("manifest.txt"), "\u{feff}bom.swf\tbom-key\r\n").unwrap();
    let run = cli(&root).args(["export-batch", "manifest.txt", out.to_str().unwrap()]).output().unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    let scripts = out.join("bom-key").join("scripts");
    assert!(scripts.is_dir(), "the explicit key receives the scripts folder");
    assert!(std::fs::read_dir(&scripts).unwrap().next().is_some(), "the AS1/2 script was written under the key");
    // The BOM is dropped before `lines`, so the second line is still line 2.
    std::fs::write(root.join("bad.txt"), "\u{feff}bom.swf\tok\r\nbom.swf\t..\r\n").unwrap();
    let run = cli(&root).args(["export-batch", "bad.txt", out.to_str().unwrap()]).output().unwrap();
    assert!(!run.status.success(), "a `..` key is rejected");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("line 2"), "the BOM must not shift line numbers: {stderr}");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn export_batch_skips_comments_and_rejects_extra_fields_and_device_names() {
    let root = temp_root("fields");
    let cases = [
        ("extra.txt", "# inputs\nx.swf\tk\textra\n", "line 2"),
        // The manifest file itself must not be named `nul.txt`: on Windows any path whose stem
        // is a reserved device name reads back as the empty NUL device, and the CLI would see
        // an empty manifest instead of the key it must reject.
        ("nulkey.txt", "x.swf\tNUL\n", "reserved"),
        ("com.txt", "x.swf\tout/com1.txt\n", "reserved"),
        ("sigma.txt", "x.swf\tAΣ\ny.swf\taς\n", "line 2"),
    ];
    for (file, manifest, want) in cases {
        std::fs::write(root.join(file), manifest).unwrap();
        let run = cli(&root).args(["export-batch", file, root.join("out").to_str().unwrap()]).output().unwrap();
        assert!(!run.status.success(), "{file}: expected rejection");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains(want), "{file}: {stderr}");
    }
    assert!(!root.join("out").exists(), "validation happens before scheduling");
    std::fs::remove_dir_all(&root).ok();
}

/// A minimal AS1/2 movie with one constant-condition script, the record the `pcode` command
/// reads for an AS1/2 script name.
fn as2_flag_dependent_swf() -> lumen::Swf {
    use lumen::action::compile::{compile, Target};
    let bytes = compile("if(1!=5){trace(\"OK\");} else {trace(\"FAIL\");}", 10, Target::Actions, &[], None).unwrap().actions.to_bytes();
    lumen::Swf::new(
        10,
        lumen::types::Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        vec![
            lumen::tags::Tag::new(lumen::tags::code::DO_ACTION, bytes),
            lumen::tags::Tag::new(lumen::tags::code::SHOW_FRAME, vec![]),
            lumen::tags::Tag::new(lumen::tags::code::END, vec![]),
        ],
    )
}

/// `pcode <as2 name> --deobfuscate` must reach the AS1/2 record: the plain run keeps both
/// branches of the constant condition, the flagged run folds it.
#[test]
fn pcode_as2_respects_the_deobfuscate_flag() {
    let root = temp_root("pcode-flag");
    let swf = as2_flag_dependent_swf();
    let file = root.join("as2_obf.swf");
    std::fs::write(&file, swf.save(&lumen::SaveOptions { compression: lumen::Compression::None, encrypt: false }).unwrap()).unwrap();
    let name = lumen::action::scripts::export_paths(&lumen::action::scripts::tree(&swf))
        .into_iter()
        .next()
        .expect("the movie has one DoAction script")
        .0;
    let run = |flag: bool| {
        let mut args: Vec<String> = vec!["pcode".into(), file.to_string_lossy().into_owned(), name.clone()];
        if flag {
            args.push("--deobfuscate".into());
        }
        cli(&root).args(args).output().unwrap()
    };
    let plain = run(false);
    assert!(plain.status.success(), "{}", String::from_utf8_lossy(&plain.stderr));
    let plain = String::from_utf8_lossy(&plain.stdout).into_owned();
    let flagged = run(true);
    assert!(flagged.status.success(), "{}", String::from_utf8_lossy(&flagged.stderr));
    let flagged = String::from_utf8_lossy(&flagged.stdout).into_owned();
    assert!(plain.contains("Push \"FAIL\""), "the plain p-code keeps both branches:\n{plain}");
    assert!(flagged.contains("Push \"OK\"") && !flagged.contains("Push \"FAIL\""), "the flagged p-code drops the constant condition:\n{flagged}");
    assert_ne!(plain, flagged, "--deobfuscate must change the AS1/2 p-code");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn pcode_as3_respects_the_deobfuscate_flag() {
    use lumen::abc::{asm::assemble_method, pcode::method_pcode, Abc, MethodBody, MethodInfo, Script};

    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    abc.bodies.push(MethodBody { method: 0, max_stack: 2, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code: vec![0x47], exceptions: vec![], traits: vec![] });
    abc.body_of = vec![Some(0)];
    abc.scripts.push(Script { init: 0, traits: vec![] });
    let text = method_pcode(&abc, 0).replace(
        "returnvoid",
        "getlocal0\npushscope\npushtrue\niftrue done\npushstring \"unreachable\"\npop\ndone:\nreturnvoid",
    );
    assemble_method(&mut abc, 0, None, &text).unwrap();

    let mut body = vec![0; 5]; // DoABC2 flags and empty name.
    body.extend(abc.to_bytes());
    let swf = lumen::Swf::new(
        10,
        lumen::types::Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        vec![
            lumen::tags::Tag::new(lumen::tags::code::DO_ABC2, body),
            lumen::tags::Tag::new(lumen::tags::code::SHOW_FRAME, vec![]),
            lumen::tags::Tag::new(lumen::tags::code::END, vec![]),
        ],
    );
    let root = temp_root("pcode-as3-flag");
    std::fs::write(root.join("as3_obf.swf"), swf.save(&lumen::SaveOptions { compression: lumen::Compression::None, encrypt: false }).unwrap()).unwrap();
    for method in [&[][..], &["--method", "script initializer"][..]] {
        let run = |flag| {
            let mut cmd = cli(&root);
            cmd.args(["pcode", "as3_obf.swf", "script_0"]).args(method);
            if flag {
                cmd.arg("--deobfuscate");
            }
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap()
        };
        let raw = run(false);
        let deobfuscated = run(true);
        assert!(raw.contains("pushstring \"unreachable\"") && raw.contains("iftrue"), "{method:?}:\n{raw}");
        assert!(deobfuscated.contains("returnvoid") && !deobfuscated.contains("unreachable") && !deobfuscated.contains("iftrue"), "{method:?}:\n{deobfuscated}");
    }
    std::fs::remove_dir_all(&root).ok();
}
