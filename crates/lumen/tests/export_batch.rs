//! Batch script export: worker-count equivalence, heavy-SWF pack sharding and per-input
//! failure isolation.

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
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Asserts both sorted (path, bytes) lists describe the same files, naming the differences.
fn assert_same_files(tag: &str, got: &[(String, Vec<u8>)], want: &[(String, Vec<u8>)]) {
    let g = got.iter().cloned().collect::<std::collections::HashMap<String, Vec<u8>>>();
    let w = want.iter().cloned().collect::<std::collections::HashMap<String, Vec<u8>>>();
    let only_g: Vec<String> = got.iter().filter(|(p, _)| !w.contains_key(p)).map(|(p, _)| p.clone()).collect();
    let only_w: Vec<String> = want.iter().filter(|(p, _)| !g.contains_key(p)).map(|(p, _)| p.clone()).collect();
    let diff: Vec<String> = want.iter().filter(|(p, t)| g.get(p) != Some(t)).map(|(p, _)| p.clone()).collect();
    assert!(only_g.is_empty() && only_w.is_empty() && diff.is_empty(), "{tag}: only_got={only_g:?} only_want={only_w:?} differing={diff:?}");
}

fn written_save(swf: &lumen::Swf, root: &Path) {
    let bytes = swf.save(&lumen::SaveOptions { compression: lumen::Compression::None, encrypt: false }).unwrap();
    std::fs::write(root.join("swf.swf"), bytes).unwrap();
}

#[test]
fn worker_counts_produce_identical_output() {
    let Some(as3) = corpus("as3/as3.swf") else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    // Equal weights exercise the input-order tie-break of the schedule.
    let inputs = [BatchInput { input: as3.clone(), key: "first".into() }, BatchInput { input: as3, key: "second".into() }];
    let mut reference: Option<Vec<(String, Vec<u8>)>> = None;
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
            Some(r) => assert_same_files(&format!("worker {threads}"), &files, r),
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

#[test]
fn error_order_is_deterministic_across_worker_counts() {
    // 40 classes x 12 methods is 561 method bodies: the batch shards it on a multi-worker pool
    // and exports it whole on a one-worker pool, so both paths report the same write failures.
    let base = lumen::Swf::new(
        10,
        lumen::types::Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        vec![lumen::tags::Tag::new(lumen::tags::code::SHOW_FRAME, vec![]), lumen::tags::Tag::new(lumen::tags::code::END, vec![])],
    );
    let swf = with_synth_abc(base, 0, 40, 12, &[]);
    let root = temp_root("error-order");
    written_save(&swf, &root);
    let inputs = [BatchInput { input: root.join("swf.swf"), key: "k".into() }];
    // The first four packs hold the case-colliding `Dup` names; occupying their paths with
    // directories makes the write fail on both paths with the same messages.
    let failing = ["Dup.as", "dup_2.as", "Dup2.as", "Dup3.as"];
    let mut seen: Vec<Vec<String>> = Vec::new();
    for threads in [1, 4] {
        let out = root.join(format!("out-{threads}"));
        let scripts = out.join("k").join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        for name in failing {
            std::fs::create_dir_all(scripts.join(name)).unwrap();
        }
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let stats = batch::batch(&pool, &inputs, &out, false);
        let o = stats.results[0].outcome.as_ref().expect("export succeeded");
        let prefix = format!("{}", out.display());
        let errors: Vec<String> = o.errors.iter().map(|e| e.replace(&prefix, "<OUT>")).collect();
        assert_eq!(errors.len(), failing.len(), "workers {threads}: {errors:?}");
        assert!(errors.windows(2).all(|w| w[0] <= w[1]), "workers {threads}: errors are sorted: {errors:?}");
        seen.push(errors);
        std::fs::remove_dir_all(&out).ok();
    }
    assert_eq!(seen[0], seen[1], "one worker and four workers report the same errors in the same order");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn single_worker_batch_streams_in_order_and_reports_the_timing_split() {
    let Some(as3) = corpus("as3/as3.swf") else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    // ok, failing, ok: one pass in input order, recovery after a failure, no schedule.
    let inputs = [
        BatchInput { input: as3.clone(), key: "a".into() },
        BatchInput { input: PathBuf::from("missing.swf"), key: "gone".into() },
        BatchInput { input: as3, key: "b".into() },
    ];
    let pool = BigStackPool::new(1, 8 << 20).unwrap();
    let root = temp_root("one-worker");
    let stats = batch::batch(&pool, &inputs, &root, false);
    assert_eq!(stats.prescan, std::time::Duration::ZERO, "the 1T path has no prescan pass");
    assert!(stats.export > std::time::Duration::ZERO, "export covers the single-pass load");
    assert!(stats.wall >= stats.export);
    assert_eq!(stats.results.len(), 3);
    let [a, gone, b] = stats.results.as_slice() else {
        panic!("results are in input order");
    };
    // Workload metadata comes from the same single pass that exports.
    assert!(a.method_bodies > 0 && a.bytecode_bytes > 0);
    let oa = a.outcome.as_ref().expect("a exported");
    assert!(oa.errors.is_empty() && oa.files > 0);
    assert!(gone.outcome.is_err(), "the missing input failed in place");
    let ob = b.outcome.as_ref().expect("b exported after the failure");
    assert!(ob.errors.is_empty() && ob.files > 0);
    assert!(!root.join("gone").exists(), "the failed input wrote nothing");
    // Elapsed stays cumulative from the batch start along the ordered pass.
    assert!(a.elapsed <= gone.elapsed && gone.elapsed <= b.elapsed);
    std::fs::remove_dir_all(&root).ok();
}

/// One ABC of `classes` classes with `methods` instance methods each; classes 0/1 collide in
/// file name so the serial dedupe produces the `_2` form.
fn synth_abc(tag: usize, classes: usize, methods: usize, extra: &[&str]) -> lumen::abc::Abc {
    use lumen::abc::pool::{mn, ns, str_id};
    use lumen::abc::{Class, Instance, MethodBody, MethodInfo, Multiname, Script, Trait, TraitData};
    let mut abc = lumen::abc::Abc::parse(&lumen::abc::Abc::empty().to_bytes()).unwrap();
    abc.constants.strings.extend(extra.iter().map(|s| s.to_string()));
    let pkg = ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let mut next = 0usize; // method 0 is the script initializer
    let mut add_method = |abc: &mut lumen::abc::Abc| {
        let m = next;
        next += 1;
        abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
        abc.bodies.push(MethodBody { method: m, max_stack: 1, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code: vec![0xD0, 0x48, 0x47], exceptions: vec![], traits: vec![] });
        m
    };
    add_method(&mut abc);
    let mut script_traits = Vec::new();
    for c in 0..classes {
        let name = match c {
            0 => "Dup".to_string(),
            1 => "dup".to_string(),
            _ => format!("Dup{c}"),
        };
        let cname = str_id(&mut abc, &name);
        let qname = mn(&mut abc, Multiname::QName { attr: false, ns: pkg, name: cname });
        let iinit = add_method(&mut abc);
        let cinit = add_method(&mut abc);
        let mut itraits = Vec::new();
        for k in 0..methods {
            let m = add_method(&mut abc);
            let mname = str_id(&mut abc, &format!("m{tag}_{c}_{k}"));
            let tmn = mn(&mut abc, Multiname::QName { attr: false, ns: pkg, name: mname });
            itraits.push(Trait { name: tmn, attrs: 0, data: TraitData::Method { disp_id: 0, method: m }, metadata: vec![] });
        }
        abc.instances.push(Instance { name: qname, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: itraits });
        abc.classes.push(Class { cinit, traits: vec![] });
        script_traits.push(Trait { name: qname, attrs: 0, data: TraitData::Class { slot_id: c, class: c }, metadata: vec![] });
    }
    abc.scripts.push(Script { init: 0, traits: script_traits });
    abc
}

/// `swf` with one more DoABC2 tag carrying a synthesized ABC.
fn with_synth_abc(mut swf: lumen::Swf, tag: usize, classes: usize, methods: usize, extra: &[&str]) -> lumen::Swf {
    let mut body = Vec::new();
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(format!("abc{tag}").as_bytes());
    body.push(0);
    body.extend_from_slice(&synth_abc(tag, classes, methods, extra).to_bytes());
    let at = swf.timeline.tags.iter().position(|t| t.code == lumen::tags::code::END).unwrap_or(swf.timeline.tags.len());
    swf.insert_tag(&[at], lumen::tags::Tag::new(lumen::tags::code::DO_ABC2, body)).unwrap();
    swf
}

/// The serial export the batch must reproduce: AS3 packs first, then the AS1/2 scripts.
fn serial_reference(swf: &lumen::Swf) -> Vec<(String, Vec<u8>)> {
    let exporter = lumen::export::Exporter::new(swf);
    exporter
        .as3_pack_sources(false, false)
        .0
        .into_iter()
        .chain(exporter.export_as2_scripts(false).into_iter().map(|(_, f)| (f.name, String::from_utf8_lossy(&f.data).into_owned())))
        .map(|(p, t)| (format!("scripts/{p}"), t.into_bytes()))
        .collect()
}

#[test]
fn heavy_swfs_shard_into_packs_and_match_the_serial_reference() {
    let Some(base) = corpus("as2/as2.swf") else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    // Two ABC tags of 40 classes x 14 bodies each (561 > 500) over an AS1/2 base: the SWF
    // shards into packs and still exports its AS1/2 scripts after them.
    let swf = with_synth_abc(lumen::Swf::parse(&std::fs::read(&base).unwrap()).unwrap(), 0, 40, 12, &[]);
    let swf = with_synth_abc(swf, 1, 40, 12, &[]);
    let reference = serial_reference(&swf);
    assert!(reference.len() > 80, "{} reference files", reference.len());
    let root = temp_root("shard");
    written_save(&swf, &root);
    let inputs = [BatchInput { input: root.join("swf.swf"), key: "shard".into() }];
    let mut reference_files: Option<Vec<(String, Vec<u8>)>> = None;
    for threads in [1, 4] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let out = root.join(format!("out-{threads}"));
        let stats = batch::batch(&pool, &inputs, &out, false);
        let o = stats.results[0].outcome.as_ref().expect("export succeeded");
        assert!(o.errors.is_empty(), "{}", o.errors.join("\n"));
        let files = collect(&out.join("shard"));
        match &reference_files {
            Some(r) => assert_same_files(&format!("worker {threads}"), &files, r),
            None => reference_files = Some(files),
        }
        std::fs::remove_dir_all(&out).ok();
    }
    // The merged output is exactly the serial export: every pack path and byte matches.
    assert_same_files("final", reference_files.as_ref().unwrap(), &reference);
    // The name collision dedupe produced the natural `_2`/`_3` forms across the two ABCs.
    let names: Vec<&str> = reference_files.as_ref().unwrap().iter().map(|(p, _)| p.as_str()).collect();
    for expected in ["scripts/Dup.as", "scripts/dup_2.as", "scripts/Dup_3.as"] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn an_ambiguous_abc_keeps_the_whole_swf_on_the_serial_path() {
    let Some(base) = corpus("as2/as2.swf") else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    // The identifier-pool conflict (`Embed` stems taken twice, `if` reserved as a stem) must
    // not shard: the whole SWF stays on the serial export path.
    let swf = with_synth_abc(lumen::Swf::parse(&std::fs::read(&base).unwrap()).unwrap(), 0, 40, 12, &["Embed$0-1", "Embed$0-2", "if$0-1"]);
    let reference = serial_reference(&swf);
    let root = temp_root("ambiguous");
    written_save(&swf, &root);
    let inputs = [BatchInput { input: root.join("swf.swf"), key: "serial".into() }];
    let pool = BigStackPool::new(4, 8 << 20).unwrap();
    let stats = batch::batch(&pool, &inputs, &root, false);
    let o = stats.results[0].outcome.as_ref().expect("export succeeded");
    assert!(o.errors.is_empty(), "{}", o.errors.join("\n"));
    let got = collect(&root.join("serial"));
    assert_same_files("fallback", &got, &reference);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn multiple_heavy_swfs_stream_under_bounded_admission() {
    let Some(base) = corpus("as2/as2.swf") else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    let base_swf = lumen::Swf::parse(&std::fs::read(&base).unwrap()).unwrap();
    let add_packages = |mut swf: lumen::Swf, tag: usize, heavy_class: usize| {
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(format!("abc{tag}").as_bytes());
        body.push(0);
        body.extend_from_slice(&synth_abc_packages(tag, 40, 12, heavy_class, 3, &[]).to_bytes());
        let at = swf.timeline.tags.iter().position(|t| t.code == lumen::tags::code::END).unwrap_or(swf.timeline.tags.len());
        swf.insert_tag(&[at], lumen::tags::Tag::new(lumen::tags::code::DO_ABC2, body)).unwrap();
        swf
    };
    // Five heavy SWFs (more than 500 bodies each, mixing flat and case-folded package layouts
    // over an AS1/2 base) and two light ones; each is its own serial reference.
    let mut swfs: Vec<lumen::Swf> = Vec::new();
    for n in 0..5usize {
        let swf = if n % 2 == 0 { with_synth_abc(base_swf.clone(), n, 40, 12, &[]) } else { add_packages(base_swf.clone(), n, 1 + n) };
        swfs.push(swf);
    }
    swfs.push(base_swf.clone());
    swfs.push(with_synth_abc(base_swf.clone(), 9, 3, 2, &[]));
    let root = temp_root("admission");
    let mut inputs = Vec::new();
    let mut references = Vec::new();
    for (n, swf) in swfs.iter().enumerate() {
        std::fs::write(root.join(format!("in{n}.swf")), swf.save(&lumen::SaveOptions { compression: lumen::Compression::None, encrypt: false }).unwrap()).unwrap();
        inputs.push(BatchInput { input: root.join(format!("in{n}.swf")), key: format!("k{n}") });
        let reference_root = root.join(format!("ref{n}"));
        lumen::export::Exporter::new(swf).write_all(&reference_root, &[lumen::export::Kind::Scripts], lumen::export::Options::default());
        references.push(collect(&reference_root));
    }
    for threads in [1, 2, 4, 8] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let out = root.join(format!("out-{threads}"));
        let stats = batch::batch(&pool, &inputs, &out, false);
        assert_eq!(stats.results.len(), inputs.len());
        for (n, r) in stats.results.iter().enumerate() {
            let o = r.outcome.as_ref().expect("export succeeded");
            assert!(o.errors.is_empty(), "{}", o.errors.join("\n"));
            assert_eq!(o.files, references[n].len(), "workers {threads}, input {n}: file count");
            assert_same_files(&format!("workers {threads}, input {n}"), &collect(&out.join(format!("k{n}"))), &references[n]);
        }
        std::fs::remove_dir_all(&out).ok();
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn case_folded_directories_follow_the_serial_creation_order() {
    let Some(base) = corpus("as2/as2.swf") else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    // One heavy pack renders into `mail`, the light ones into `Mail`: the heaviest task must
    // not win the directory case on a case-insensitive file system, the serial creation
    // order does. The ground truth is the serial export written to disk.
    let mut swf = lumen::Swf::parse(&std::fs::read(&base).unwrap()).unwrap();
    let mut body = Vec::new();
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(b"abc0");
    body.push(0);
    body.extend_from_slice(&synth_abc_packages(0, 40, 12, 1, 30, &[]).to_bytes());
    let at = swf.timeline.tags.iter().position(|t| t.code == lumen::tags::code::END).unwrap_or(swf.timeline.tags.len());
    swf.insert_tag(&[at], lumen::tags::Tag::new(lumen::tags::code::DO_ABC2, body)).unwrap();
    let reference_root = temp_root("case-ref");
    lumen::export::Exporter::new(&swf).write_all(&reference_root, &[lumen::export::Kind::Scripts], lumen::export::Options::default());
    let reference = collect(&reference_root);
    // On a case-insensitive file system the serial tree keeps one spelling per directory:
    // whichever the serial order created first (`Mail`, the first pack's package).
    assert!(reference.iter().any(|(p, _)| p.contains("/Mail/")), "fixture needs the Mail directory");
    let root = temp_root("case-batch");
    written_save(&swf, &root);
    let inputs = [BatchInput { input: root.join("swf.swf"), key: "shard".into() }];
    let pool = BigStackPool::new(4, 8 << 20).unwrap();
    let stats = batch::batch(&pool, &inputs, &root, false);
    let o = stats.results[0].outcome.as_ref().expect("export succeeded");
    assert!(o.errors.is_empty(), "{}", o.errors.join("\n"));
    assert_same_files("case-fold", &collect(&root.join("shard")), &reference);
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&reference_root).ok();
}

/// `synth_abc` with a package per class and one class carrying `multiplier` times the
/// methods, so its pack is the heaviest while its directory sorts later in serial order.
fn synth_abc_packages(tag: usize, classes: usize, methods: usize, heavy_class: usize, multiplier: usize, extra: &[&str]) -> lumen::abc::Abc {
    use lumen::abc::pool::{mn, ns, str_id};
    use lumen::abc::{Class, Instance, MethodBody, MethodInfo, Multiname, Script, Trait, TraitData};
    let mut abc = lumen::abc::Abc::parse(&lumen::abc::Abc::empty().to_bytes()).unwrap();
    abc.constants.strings.extend(extra.iter().map(|s| s.to_string()));
    let mut next = 0usize;
    let mut add_method = |abc: &mut lumen::abc::Abc| {
        let m = next;
        next += 1;
        abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
        abc.bodies.push(MethodBody { method: m, max_stack: 1, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code: vec![0xD0, 0x48, 0x47], exceptions: vec![], traits: vec![] });
        m
    };
    add_method(&mut abc);
    let mut script_traits = Vec::new();
    for c in 0..classes {
        let pkg_name = if c % 2 == 0 { "Mail" } else { "mail" };
        let pkg = ns(&mut abc, lumen::abc::ns_kind::PACKAGE, pkg_name);
        let cname = str_id(&mut abc, &format!("Dup{c}"));
        let qname = mn(&mut abc, Multiname::QName { attr: false, ns: pkg, name: cname });
        let count = if c == heavy_class { methods * multiplier } else { methods };
        let iinit = add_method(&mut abc);
        let cinit = add_method(&mut abc);
        let mut itraits = Vec::new();
        for k in 0..count {
            let m = add_method(&mut abc);
            let mname = str_id(&mut abc, &format!("m{tag}_{c}_{k}"));
            let tmn = mn(&mut abc, Multiname::QName { attr: false, ns: pkg, name: mname });
            itraits.push(Trait { name: tmn, attrs: 0, data: TraitData::Method { disp_id: 0, method: m }, metadata: vec![] });
        }
        abc.instances.push(Instance { name: qname, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: itraits });
        abc.classes.push(Class { cinit, traits: vec![] });
        script_traits.push(Trait { name: qname, attrs: 0, data: TraitData::Class { slot_id: c, class: c }, metadata: vec![] });
    }
    abc.scripts.push(Script { init: 0, traits: script_traits });
    abc
}
