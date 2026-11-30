//! Batch script export: worker-count equivalence and per-input failure isolation.

use lumen::abc::decomp::BigStackPool;
use lumen::export::batch::{self, BatchInput};
use std::path::{Path, PathBuf};

fn corpus(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../corpus/libsrc/ffdec_lib/testdata/{name}"));
    p.exists().then_some(p)
}

/// Every written file as (relative path, bytes), sorted for comparison.
fn collect(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn go(dir: &Path, rel: &str, out: &mut Vec<(String, Vec<u8>)>) {
        for e in std::fs::read_dir(dir).expect("read_dir") {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            if p.is_dir() {
                go(&p, &rel, out);
            } else {
                out.push((rel, std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    go(root, "", &mut out);
    out.sort();
    out
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lumen-batch-{tag}-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    root
}

#[test]
fn worker_counts_produce_identical_output() {
    let Some(as3) = corpus("as3/as3.swf") else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    // Equal weights exercise the input-order tie-break of the schedule.
    let inputs = [BatchInput { input: as3.clone(), key: "first".into() }, BatchInput { input: as3, key: "second".into() }];
    let mut reference = None;
    for threads in [1, 4] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let root = temp_root(&format!("eq-{threads}"));
        let stats = batch::batch(&pool, &inputs, &root, false);
        assert_eq!(stats.results.len(), inputs.len());
        assert!(stats.results.iter().all(|r| r.method_bodies > 0));
        assert_eq!(stats.results[0].method_bodies, stats.results[1].method_bodies);
        for r in &stats.results {
            let o = r.outcome.as_ref().expect("export succeeded");
            assert!(o.errors.is_empty(), "{}", o.errors.join("\n"));
            assert!(o.files > 0, "scripts were written");
        }
        let files = collect(&root);
        match &reference {
            Some(r) => assert_eq!(&files, r, "worker count {threads} produced different output"),
            None => reference = Some(files),
        }
        std::fs::remove_dir_all(&root).ok();
    }
}

#[test]
fn a_failing_input_does_not_stop_the_batch() {
    let Some(as3) = corpus("as3/as3.swf") else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    let inputs = [BatchInput { input: as3, key: "ok".into() }, BatchInput { input: PathBuf::from("missing.swf"), key: "gone".into() }];
    let pool = BigStackPool::new(2, 8 << 20).unwrap();
    let root = temp_root("isolation");
    let stats = batch::batch(&pool, &inputs, &root, false);
    let ok = stats.results[0].outcome.as_ref().expect("the readable input exported");
    assert!(ok.errors.is_empty() && ok.files > 0);
    assert!(stats.results[1].outcome.is_err(), "the missing input failed");
    assert!(!root.join("gone").exists(), "the failed input wrote nothing");
    std::fs::remove_dir_all(&root).ok();
}
