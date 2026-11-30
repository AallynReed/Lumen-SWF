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
