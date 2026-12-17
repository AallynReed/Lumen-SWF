//! Selective script export and AST visitation on synthetic FWS movies.
//!
//! Covers `Exporter::write_scripts_filtered`, `Exporter::visit_script_asts`, the batch
//! variants on 1 and 4 workers, collision-suffixed pack paths, AS1/2 and AS3 ASTs, per-pack
//! visitor panic isolation, unreadable inputs, and a malformed unselected pack.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use lumen::abc::decomp::BigStackPool;
use lumen::abc::ns_kind::PACKAGE;
use lumen::abc::pool::{mn, ns, qname, str_id};
use lumen::abc::{Abc, Class, Instance, MethodBody, MethodInfo, Multiname, Script, Trait, TraitData};
use lumen::action::compile::{compile, Target};
use lumen::export::batch::{self, BatchInput};
use lumen::export::{AstVisit, Exporter, ScriptAst};
use lumen::tags::{code, Tag};
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf};

/// `getlocal0; returnvalue; returnvoid`: an ordinary body the decompiler converts.
const NORMAL_BODY: [u8; 3] = [0xD0, 0x48, 0x47];
/// `getlocal0; newfunction 999; returnvalue`: method 999 does not exist, so printing the
/// `NewFunction` panics inside conversion and the pack surfaces a decompilation error.
const BROKEN_BODY: [u8; 5] = [0xD0, 0x40, 0xE7, 0x07, 0x48];

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lumen-inspect-{tag}-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Every written file as (scripts-relative path, bytes), sorted for comparison.
fn collect(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn go(dir: &Path, rel: &str, out: &mut Vec<(String, Vec<u8>)>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries {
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

fn assert_same_files(tag: &str, got: &[(String, Vec<u8>)], want: &[(String, Vec<u8>)]) {
    let g = got.iter().cloned().collect::<BTreeMap<String, Vec<u8>>>();
    let w = want.iter().cloned().collect::<BTreeMap<String, Vec<u8>>>();
    let only_g: Vec<&String> = g.keys().filter(|p| !w.contains_key(*p)).collect();
    let only_w: Vec<&String> = w.keys().filter(|p| !g.contains_key(*p)).collect();
    let diff: Vec<&String> = w.keys().filter(|p| g.get(*p) != w.get(*p)).collect();
    assert!(only_g.is_empty() && only_w.is_empty() && diff.is_empty(), "{tag}: only_got={only_g:?} only_want={only_w:?} differing={diff:?}");
}

fn save_fws(swf: &Swf) -> Vec<u8> {
    let data = swf.save(&SaveOptions { compression: Compression::None, encrypt: false }).unwrap();
    assert_eq!(&data[..3], b"FWS", "the synthetic movie stays an uncompressed FWS");
    data
}

fn write_fws(swf: &Swf, path: &Path) {
    std::fs::write(path, save_fws(swf)).unwrap();
}

fn add_body(abc: &mut Abc, code: Vec<u8>) -> usize {
    add_body_with_return(abc, code, 0)
}

fn add_body_with_return(abc: &mut Abc, code: Vec<u8>, return_type: usize) -> usize {
    let method = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    abc.bodies.push(MethodBody { method, max_stack: 1, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code, exceptions: vec![], traits: vec![] });
    method
}

/// One script with a public class per `(package, name)`; class `c`'s first method uses
/// `broken` when it matches `(c, code)`. Every class contributes two initializer bodies plus
/// its methods.
fn synth_abc_with_packages(tag: usize, classes: &[(&str, &str)], methods: usize, broken: Option<(usize, Vec<u8>)>) -> Abc {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let init = add_body(&mut abc, NORMAL_BODY.to_vec());
    let mut package_ids: Vec<(&str, usize)> = Vec::new();
    let mut script_traits = Vec::new();
    for (c, &(package, name)) in classes.iter().enumerate() {
        let pkg = match package_ids.iter().position(|(p, _)| *p == package) {
            Some(i) => package_ids[i].1,
            None => {
                let id = ns(&mut abc, PACKAGE, package);
                package_ids.push((package, id));
                id
            }
        };
        let qn = qname(&mut abc, pkg, name);
        let iinit = add_body(&mut abc, NORMAL_BODY.to_vec());
        let cinit = add_body(&mut abc, NORMAL_BODY.to_vec());
        let class = abc.instances.len();
        let mut itraits = Vec::new();
        for k in 0..methods {
            let code = match &broken {
                Some((bad, body)) if *bad == c && k == 0 => body.clone(),
                _ => NORMAL_BODY.to_vec(),
            };
            let m = add_body(&mut abc, code);
            let mname = str_id(&mut abc, &format!("m{tag}_{c}_{k}"));
            let tmn = mn(&mut abc, Multiname::QName { attr: false, ns: pkg, name: mname });
            itraits.push(Trait { name: tmn, attrs: 0, data: TraitData::Method { disp_id: 0, method: m }, metadata: vec![] });
        }
        abc.instances.push(Instance { name: qn, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: itraits });
        abc.classes.push(Class { cinit, traits: vec![] });
        script_traits.push(Trait { name: qn, attrs: 0, data: TraitData::Class { slot_id: c, class }, metadata: vec![] });
    }
    abc.scripts.push(Script { init, traits: script_traits });
    assert_eq!(abc.methods.len(), 1 + classes.len() * (2 + methods));
    abc
}

fn synth_abc(tag: usize, names: &[&str], methods: usize, broken: Option<(usize, Vec<u8>)>) -> Abc {
    let classes: Vec<(&str, &str)> = names.iter().map(|name| ("", *name)).collect();
    synth_abc_with_packages(tag, &classes, methods, broken)
}

/// Nested packages whose spellings collide only case-insensitively: the full plan renders
/// `Foo/X/A.as` first and `foo/Y/B.as` second. `foo/x/C.as` shares the `x`/`X` fold under the
/// distinct sensitive parents `foo`/`Foo`.
fn path_collision_swf() -> Swf {
    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &synth_abc_with_packages(0, &[("Foo.X", "A"), ("foo.Y", "B"), ("foo.x", "C")], 1, None));
    swf
}

/// The same collision at the head of a 561-body plan, so the batch takes the shard path on 4T.
fn heavy_collision_swf() -> Swf {
    let mut names: Vec<(&str, String)> = vec![("Foo.X", "A".into()), ("foo.Y", "B".into()), ("foo.x", "C".into())];
    for c in 3..40 {
        names.push(("", format!("Dup{c}")));
    }
    let classes: Vec<(&str, &str)> = names.iter().map(|(p, n)| (*p, n.as_str())).collect();
    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &synth_abc_with_packages(0, &classes, 12, None));
    swf
}

/// `First` returns `Embed$0-2`; the next class is `Embed$0-1`, so serial rendering allocates
/// the shared `Embed` stem before the second class and prints it as `Embed_2`.
fn synth_guard_abc(tag: usize, classes: usize, methods: usize) -> Abc {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let pkg = ns(&mut abc, PACKAGE, "");
    let embed_ret = qname(&mut abc, pkg, "Embed$0-2");
    let init = add_body(&mut abc, NORMAL_BODY.to_vec());
    let mut script_traits = Vec::new();
    for c in 0..classes {
        let name = if c == 0 {
            "First".to_string()
        } else if c == 1 {
            "Embed$0-1".to_string()
        } else {
            format!("Dup{c}")
        };
        let qn = qname(&mut abc, pkg, &name);
        let iinit = add_body(&mut abc, NORMAL_BODY.to_vec());
        let cinit = add_body(&mut abc, NORMAL_BODY.to_vec());
        let class = abc.instances.len();
        let mut itraits = Vec::new();
        for k in 0..methods {
            let m = if c == 0 && k == 0 { add_body_with_return(&mut abc, vec![0xD0, 0x48], embed_ret) } else { add_body(&mut abc, NORMAL_BODY.to_vec()) };
            let mname = str_id(&mut abc, &format!("m{tag}_{c}_{k}"));
            let tmn = mn(&mut abc, Multiname::QName { attr: false, ns: pkg, name: mname });
            itraits.push(Trait { name: tmn, attrs: 0, data: TraitData::Method { disp_id: 0, method: m }, metadata: vec![] });
        }
        abc.instances.push(Instance { name: qn, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: itraits });
        abc.classes.push(Class { cinit, traits: vec![] });
        script_traits.push(Trait { name: qn, attrs: 0, data: TraitData::Class { slot_id: c, class }, metadata: vec![] });
    }
    abc.scripts.push(Script { init, traits: script_traits });
    assert_eq!(abc.methods.len(), 1 + classes * (2 + methods));
    abc
}

fn guard_swf(classes: usize, methods: usize) -> Swf {
    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &synth_guard_abc(0, classes, methods));
    swf
}

/// The full-export file whose physical path case-folds to `scripts/{logical}`. On a
/// case-insensitive volume this is the spelling the first full-plan directory kept; on a
/// case-sensitive volume it is the exact file.
fn selected_physical(full: &[(String, Vec<u8>)], logical: &str) -> Vec<(String, Vec<u8>)> {
    let rel = format!("scripts/{logical}");
    full.iter().filter(|(p, _)| p.eq_ignore_ascii_case(&rel)).cloned().collect()
}

fn empty_fws() -> Swf {
    let swf = Swf::new(10, Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 }, 24.0, 1, vec![Tag::new(code::SHOW_FRAME, vec![]), Tag::new(code::END, vec![])]);
    let data = save_fws(&swf);
    Swf::parse(&data).expect("the synthetic FWS parses")
}

fn append_tag(swf: &mut Swf, t: Tag) {
    let at = swf.timeline.tags.iter().position(|t| t.code == code::END).unwrap_or(swf.timeline.tags.len());
    swf.insert_tag(&[at], t).unwrap();
}

fn add_abc_tag(swf: &mut Swf, tag: usize, abc: &Abc) {
    let mut body = Vec::new();
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(format!("abc{tag}").as_bytes());
    body.push(0);
    body.extend_from_slice(&abc.to_bytes());
    append_tag(swf, Tag::new(code::DO_ABC2, body));
}

fn add_as2_tag(swf: &mut Swf) {
    let actions = compile("trace(1);", 10, Target::Actions, &[], None).unwrap().actions.to_bytes();
    append_tag(swf, Tag::new(code::DO_ACTION, actions));
}

/// Five AS3 packs: `Dup.as`, `dup_2.as`, `Dup2.as` + the script-initializer pack, then
/// `Dup_3.as`, `Other.as` + its initializer pack; plus one DoAction script.
fn mixed_swf() -> Swf {
    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &synth_abc(0, &["Dup", "dup", "Dup2"], 2, None));
    add_abc_tag(&mut swf, 1, &synth_abc(1, &["Dup", "Other"], 1, None));
    add_as2_tag(&mut swf);
    swf
}

/// One ABC with 40 classes x 12 methods: 561 method bodies, over the 500-body shard threshold,
/// and only ordinary identifiers in the pool, so `abc_shard_safe` stays true.
fn heavy_swf() -> Swf {
    let mut names = Vec::new();
    for c in 0..40 {
        names.push(match c {
            0 => "Dup".to_string(),
            1 => "dup".to_string(),
            _ => format!("Dup{c}"),
        });
    }
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &synth_abc(0, &refs, 12, None));
    swf
}

fn as3_paths(swf: &Swf) -> Vec<String> {
    Exporter::new(swf).as3_pack_sources(false, false).0.into_iter().map(|(p, _)| p).collect()
}

fn as3_bytes(swf: &Swf, want: impl Fn(&str) -> bool) -> Vec<(String, Vec<u8>)> {
    Exporter::new(swf)
        .as3_pack_sources(false, false)
        .0
        .into_iter()
        .filter(|(p, _)| want(p.as_str()))
        .map(|(p, t)| (format!("scripts/{p}"), t.into_bytes()))
        .collect()
}

fn as2_names(swf: &Swf) -> Vec<String> {
    Exporter::new(swf).export_as2_scripts(false).into_iter().map(|(_, f)| f.name).collect()
}

fn ast_summary(_path: &str, ast: ScriptAst<'_>) -> String {
    match ast {
        ScriptAst::As3 { ast, .. } => {
            let (mut methods, mut failed) = (0, 0);
            for (_, r) in ast.methods() {
                methods += 1;
                failed += usize::from(r.is_err());
            }
            format!("as3:{methods}:{failed}")
        }
        ScriptAst::As2(items) => format!("as2:{}", items.len()),
    }
}

fn pair<R: Clone>(visits: &[AstVisit<R>]) -> Vec<(String, R)> {
    visits.iter().map(|v| (v.path.clone(), v.value.clone())).collect()
}

fn assert_collision_suffixes(paths: &[String]) {
    for want in ["Dup.as", "dup_2.as", "Dup_3.as"] {
        assert!(paths.iter().any(|p| p == want), "missing {want} in {paths:?}");
    }
}

#[test]
fn filtered_export_matches_serial_as3_subset_and_resolves_collisions() {
    let swf = mixed_swf();
    let serial = as3_paths(&swf);
    assert_collision_suffixes(&serial);
    let expected = as3_bytes(&swf, |_| true);
    let root = temp_root("filtered");

    // Full selection is byte-identical to the serial AS3 pack export.
    let full = root.join("full");
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&full, |_| true);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(files, expected.len());
    assert_same_files("full filtered export", &collect(&full), &expected);

    // `write_scripts_filtered` is AS3-only: the DoAction tail is not written.
    let as2 = as2_names(&swf);
    assert!(!as2.is_empty(), "the mixed fixture has an AS1/2 script");
    let wrote_as2 = collect(&full).iter().any(|(p, _)| p.strip_prefix("scripts/").is_some_and(|rel| as2.iter().any(|n| n == rel)));
    assert!(!wrote_as2, "the selective writer wrote an AS1/2 script: {as2:?}");

    // A subset keeps the collision-resolved paths and writes exactly the selected files.
    let selected = ["Dup.as", "dup_2.as", "Other.as"];
    let calls = Mutex::new(Vec::new());
    let subset = root.join("subset");
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&subset, |p| {
        calls.lock().unwrap().push(p.to_string());
        selected.contains(&p)
    });
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(files, selected.len());
    let want: Vec<(String, Vec<u8>)> =
        expected.iter().filter(|(p, _)| selected.contains(&p.strip_prefix("scripts/").unwrap())).cloned().collect();
    assert_same_files("subset filtered export", &collect(&subset), &want);
    assert_eq!(calls.into_inner().unwrap(), serial, "the filter sees every resolved path once, in serial order");

    // An empty filter renders and writes nothing.
    let empty = root.join("empty");
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&empty, |_| false);
    assert_eq!(files, 0);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(collect(&empty).is_empty(), "an empty filter wrote files");

    // The filter runs during the path scan, before any rendering or write, so its panic
    // propagates without leaving output behind.
    let panicked = root.join("panicked");
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Exporter::new(&swf).write_scripts_filtered(&panicked, |p| if p == "Dup.as" { panic!("filter panic") } else { true })
    }));
    assert!(r.is_err(), "a filter panic propagates");
    assert!(collect(&panicked).is_empty(), "nothing is written before the path scan finishes");

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn visit_script_asts_reaches_as3_and_as2_on_stable_paths() {
    let swf = mixed_swf();
    let expected: Vec<String> = as3_paths(&swf).into_iter().chain(as2_names(&swf)).collect();
    let (visits, errors) = Exporter::new(&swf).visit_script_asts(ast_summary);
    assert!(errors.is_empty(), "{errors:?}");
    let got: Vec<String> = visits.iter().map(|v| v.path.clone()).collect();
    assert_eq!(got, expected, "AS3 packs in serial order, then the AS1/2 tail");
    assert!(visits.iter().any(|v| v.value.starts_with("as3:")), "AS3 ASTs visited");
    let as2 = visits.iter().find(|v| v.value.starts_with("as2:")).expect("AS1/2 AST visited");
    assert!(as2.value != "as2:0", "the DoAction script has statements");

    // Values are owned clones, and a second call reports the same paths and values.
    let owned: BTreeMap<String, String> = visits.iter().map(|v| (v.path.clone(), v.value.clone())).collect();
    assert_eq!(owned.len(), visits.len(), "paths are unique");
    let (again, again_errors) = Exporter::new(&swf).visit_script_asts(ast_summary);
    assert!(again_errors.is_empty(), "{again_errors:?}");
    assert_eq!(pair(&again), pair(&visits), "visits are stable across calls");
}

/// Builds the heavy/light/bad/missing inputs under `root` and returns them with the two
/// valid in-memory movies used for the serial expectations.
fn batch_fixture(root: &Path) -> (Vec<BatchInput>, Swf, Swf) {
    let heavy = heavy_swf();
    let light = mixed_swf();
    write_fws(&heavy, &root.join("heavy.swf"));
    write_fws(&light, &root.join("light.swf"));
    std::fs::write(root.join("bad.swf"), b"not a SWF").unwrap();
    let inputs = vec![
        BatchInput { input: root.join("heavy.swf"), key: "heavy".into() },
        BatchInput { input: root.join("light.swf"), key: "light".into() },
        BatchInput { input: root.join("bad.swf"), key: "bad".into() },
        BatchInput { input: root.join("gone.swf"), key: "gone".into() },
    ];
    (inputs, heavy, light)
}

fn filtered_select(key: &str, path: &str) -> bool {
    match key {
        "heavy" => ["Dup.as", "dup_2.as", "Dup10.as"].contains(&path),
        "light" => ["dup_2.as", "Other.as"].contains(&path),
        _ => false,
    }
}

#[test]
fn batch_filtered_matches_direct_subset_on_one_and_four_workers() {
    let root = temp_root("batch-filtered");
    let (inputs, heavy, light) = batch_fixture(&root);
    let expected_heavy = as3_bytes(&heavy, |p| filtered_select("heavy", p));
    let expected_light = as3_bytes(&light, |p| filtered_select("light", p));
    assert_eq!(expected_heavy.len(), 3, "every selected heavy pack exists");
    assert_eq!(expected_light.len(), 2, "the collision-suffixed light pack is selected");
    assert!(as3_paths(&heavy).iter().any(|p| p == "Dup10.as"), "the heavy fixture has the expected collision plan");

    let mut files_ref: Option<(Vec<(String, Vec<u8>)>, Vec<(String, Vec<u8>)>)> = None;
    let mut summary_ref: Option<Vec<(usize, u64)>> = None;
    let mut errors_ref: Option<Vec<Option<String>>> = None;
    for threads in [1, 4] {
        let calls = Mutex::new(Vec::new());
        let out = root.join(format!("out-{threads}"));
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let stats = batch::batch_filtered(&pool, &inputs, &out, false, |key, path| {
            calls.lock().unwrap().push((key.to_string(), path.to_string()));
            filtered_select(key, path)
        });
        assert_eq!(stats.results.len(), inputs.len());
        for (i, key) in [(0, "heavy"), (1, "light")] {
            let outcome = stats.results[i].outcome.as_ref().expect("the valid input exports");
            assert!(outcome.errors.is_empty(), "workers {threads}, {key}: {:?}", outcome.errors);
            let expected = if i == 0 { &expected_heavy } else { &expected_light };
            assert_eq!(outcome.files, expected.len(), "workers {threads}, {key}: file count");
            assert_same_files(&format!("workers {threads}, {key} filtered"), &collect(&out.join(key)), expected);
        }
        assert!(stats.results[0].method_bodies > 500, "the heavy input shards: {} bodies", stats.results[0].method_bodies);
        for i in [2, 3] {
            assert!(stats.results[i].outcome.is_err(), "workers {threads}: invalid input {i} failed");
            assert!(!out.join(inputs[i].key.as_str()).exists(), "a failed input wrote nothing");
        }

        let files_now = (collect(&out.join("heavy")), collect(&out.join("light")));
        match &files_ref {
            Some(r) => {
                assert_same_files(&format!("workers {threads}, heavy vs 1T"), &files_now.0, &r.0);
                assert_same_files(&format!("workers {threads}, light vs 1T"), &files_now.1, &r.1);
            }
            None => files_ref = Some(files_now),
        }

        let summaries: Vec<(usize, u64)> = stats.results.iter().map(|r| (r.method_bodies, r.bytecode_bytes)).collect();
        match &summary_ref {
            Some(r) => assert_eq!(&summaries, r, "workers {threads}: the workload summaries match"),
            None => summary_ref = Some(summaries),
        }
        let errors: Vec<Option<String>> = stats.results.iter().map(|r| r.outcome.as_ref().err().cloned()).collect();
        match &errors_ref {
            Some(r) => assert_eq!(&errors, r, "workers {threads}: load errors match"),
            None => errors_ref = Some(errors),
        }

        // The predicate sees the key with every pack's full-plan path exactly once, whether
        // the input runs whole or sharded.
        let mut calls = calls.into_inner().unwrap();
        calls.sort();
        let mut want = Vec::new();
        for (key, swf) in [("heavy", &heavy), ("light", &light)] {
            for p in as3_paths(swf) {
                want.push((key.to_string(), p));
            }
        }
        want.sort();
        assert_eq!(calls, want, "workers {threads}: filter calls");
        std::fs::remove_dir_all(&out).ok();
    }
    assert!(files_ref.is_some() && summary_ref.is_some() && errors_ref.is_some());

    // Whole-SWF edge cases: an all-false selection writes nothing, and a panicking filter is
    // reported on that input without partial output.
    let light_only = std::slice::from_ref(&inputs[1]);
    let edge_root = root.join("edge");
    let pool = BigStackPool::new(1, 8 << 20).unwrap();
    let stats = batch::batch_filtered(&pool, light_only, &edge_root, false, |_, _| false);
    assert_eq!(stats.results.len(), 1);
    let outcome = stats.results[0].outcome.as_ref().expect("an empty selection still succeeds");
    assert_eq!((outcome.files, outcome.errors.len()), (0, 0));
    assert!(!edge_root.join("light").exists(), "an empty selection creates no output");
    let stats = batch::batch_filtered(&pool, light_only, &edge_root, false, |_, p| if p == "Dup.as" { panic!("filter panic") } else { true });
    assert_eq!(stats.results.len(), 1, "the whole-SWF filter panic is caught");
    let outcome = stats.results[0].outcome.as_ref().expect("the panic is reported as an error on that input");
    assert_eq!(outcome.files, 0);
    assert!(outcome.errors.iter().any(|e| e.contains("light")), "filter panic error: {:?}", outcome.errors);
    assert!(!edge_root.join("light").exists(), "the path scan panics before any write");

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn batch_visit_asts_is_write_free_and_matches_the_serial_visitor() {
    let root = temp_root("batch-visit");
    let (inputs, heavy, light) = batch_fixture(&root);
    let direct = |swf: &Swf| -> Vec<(String, String)> {
        let (visits, errors) = Exporter::new(swf).visit_script_asts(ast_summary);
        assert!(errors.is_empty(), "{errors:?}");
        pair(&visits)
    };
    let want_heavy = direct(&heavy);
    let want_light = direct(&light);
    assert!(!want_heavy.is_empty() && !want_light.is_empty());

    let mut visits_ref: Option<(Vec<(String, String)>, Vec<(String, String)>)> = None;
    let mut summary_ref: Option<Vec<(usize, u64)>> = None;
    let mut errors_ref: Option<Vec<Option<String>>> = None;
    for threads in [1, 4] {
        let keys = Mutex::new(Vec::new());
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let stats = batch::batch_visit_asts(&pool, &inputs, false, |key, path, ast| {
            keys.lock().unwrap().push(key.to_string());
            ast_summary(path, ast)
        });
        assert_eq!(stats.visits.len(), inputs.len());
        assert_eq!(stats.batch.prescan == Duration::ZERO, threads == 1, "only the 1T pass has no prescan");
        assert!(stats.batch.results[0].method_bodies > 500, "the heavy input shards: {} bodies", stats.batch.results[0].method_bodies);
        let got = (pair(&stats.visits[0]), pair(&stats.visits[1]));
        assert_eq!(got.0, want_heavy, "workers {threads}: heavy visits match the serial visitor");
        assert_eq!(got.1, want_light, "workers {threads}: light visits match the serial visitor");
        assert!(stats.visits[2].is_empty() && stats.visits[3].is_empty(), "failed loads have no visits");
        for i in 0..2 {
            let outcome = stats.batch.results[i].outcome.as_ref().expect("the valid input visits");
            assert!(outcome.errors.is_empty(), "workers {threads}: {:?}", outcome.errors);
            assert_eq!(outcome.files, 0, "visiting writes no files");
        }
        for i in [2, 3] {
            assert!(stats.batch.results[i].outcome.is_err(), "workers {threads}: invalid input {i} failed");
        }
        match &visits_ref {
            Some(r) => {
                assert_eq!(&got.0, &r.0, "workers {threads}: heavy visit order and values are stable");
                assert_eq!(&got.1, &r.1, "workers {threads}: light visit order and values are stable");
            }
            None => visits_ref = Some(got),
        }
        let summaries: Vec<(usize, u64)> = stats.batch.results.iter().map(|r| (r.method_bodies, r.bytecode_bytes)).collect();
        match &summary_ref {
            Some(r) => assert_eq!(&summaries, r, "workers {threads}: workload summaries match"),
            None => summary_ref = Some(summaries),
        }
        let errors: Vec<Option<String>> = stats.batch.results.iter().map(|r| r.outcome.as_ref().err().cloned()).collect();
        match &errors_ref {
            Some(r) => assert_eq!(&errors, r, "workers {threads}: load errors match"),
            None => errors_ref = Some(errors),
        }
        let keys = keys.into_inner().unwrap();
        assert!(keys.iter().all(|k| k == "heavy" || k == "light"), "the visitor only sees readable inputs: {keys:?}");
        assert!(keys.iter().any(|k| k == "heavy") && keys.iter().any(|k| k == "light"));
        std::fs::remove_dir_all(&root.join(format!("out-{threads}"))).ok();
    }
    assert!(visits_ref.is_some() && summary_ref.is_some() && errors_ref.is_some());

    // The visitor job never created a directory or a file.
    let names: Vec<String> = collect(&root).into_iter().map(|(p, _)| p).collect();
    assert_eq!(names, ["bad.swf", "heavy.swf", "light.swf"], "batch_visit_asts wrote outside the inputs");
    assert!(!root.join("scripts").exists());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_panicking_visitor_loses_only_its_own_pack() {
    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &synth_abc(0, &["Good", "Boom", "Later"], 1, None));
    add_as2_tag(&mut swf);
    let as2 = as2_names(&swf);
    assert_eq!(as2.len(), 1);
    let visitor = |path: &str, ast: ScriptAst<'_>| {
        if path == "Boom.as" {
            panic!("visitor boom at {path}");
        }
        ast_summary(path, ast)
    };
    let (visits, errors) = Exporter::new(&swf).visit_script_asts(visitor);
    let got: Vec<String> = visits.iter().map(|v| v.path.clone()).collect();
    let mut want = as3_paths(&swf);
    want.retain(|p| p != "Boom.as");
    want.extend(as2.clone());
    assert_eq!(got, want, "the panicking pack is skipped and the rest still visited");
    assert_eq!(errors, ["Boom.as: decompilation error"], "the panic is reported for that path only");
    assert!(visits.iter().any(|v| v.value.starts_with("as2:")), "the AS1/2 tail still runs");

    let root = temp_root("batch-panic");
    write_fws(&swf, &root.join("boom.swf"));
    let light = mixed_swf();
    write_fws(&light, &root.join("light.swf"));
    std::fs::write(root.join("bad.swf"), b"not a SWF").unwrap();
    let inputs = vec![
        BatchInput { input: root.join("boom.swf"), key: "boom".into() },
        BatchInput { input: root.join("light.swf"), key: "light".into() },
        BatchInput { input: root.join("bad.swf"), key: "bad".into() },
    ];
    let direct_light = pair(&Exporter::new(&light).visit_script_asts(ast_summary).0);
    let mut visits_ref: Option<(Vec<(String, String)>, Vec<(String, String)>)> = None;
    let mut errors_ref: Option<(Vec<String>, Option<String>)> = None;
    for threads in [1, 4] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let stats = batch::batch_visit_asts(&pool, &inputs, false, |key, path, ast| {
            let _ = key;
            if path == "Boom.as" {
                panic!("visitor boom at {path}");
            }
            ast_summary(path, ast)
        });
        assert_eq!(stats.visits.len(), inputs.len());
        assert_eq!(pair(&stats.visits[0]), pair(&visits), "the batch visitor matches the serial one");
        assert_eq!(pair(&stats.visits[1]), direct_light);
        assert!(stats.visits[2].is_empty());
        let boom = stats.batch.results[0].outcome.as_ref().expect("the panicking input still finishes");
        assert_eq!(boom.files, 0);
        assert_eq!(boom.errors, ["Boom.as: decompilation error"], "workers {threads}: the panic is isolated to its pack");
        let light_outcome = stats.batch.results[1].outcome.as_ref().expect("the other input is unaffected");
        assert!(light_outcome.errors.is_empty() && light_outcome.files == 0);
        assert!(stats.batch.results[2].outcome.is_err());
        let got = (pair(&stats.visits[0]), pair(&stats.visits[1]));
        let got_errors = (boom.errors.clone(), stats.batch.results[2].outcome.as_ref().err().cloned());
        match &visits_ref {
            Some(r) => assert_eq!(&got, r, "workers {threads}: visits are stable across worker counts"),
            None => visits_ref = Some(got),
        }
        match &errors_ref {
            Some(r) => assert_eq!(&got_errors, r, "workers {threads}: errors are stable across worker counts"),
            None => errors_ref = Some(got_errors),
        }
    }
    assert!(visits_ref.is_some() && errors_ref.is_some());
    let names: Vec<String> = collect(&root).into_iter().map(|(p, _)| p).collect();
    assert_eq!(names, ["bad.swf", "boom.swf", "light.swf"], "the visitor batch wrote nothing");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_malformed_unselected_pack_is_never_converted() {
    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &synth_abc(0, &["Good", "Broken"], 1, Some((1, BROKEN_BODY.to_vec()))));
    let root = temp_root("malformed");

    // The malformed body is a deterministic conversion error that a full export writes.
    let full = root.join("full");
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&full, |_| true);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(files, as3_paths(&swf).len(), "Good, Broken and the script-initializer pack");
    let full_files = collect(&full);
    let broken = full_files.iter().find(|(p, _)| p.ends_with("Broken.as")).expect("Broken.as is written");
    assert!(String::from_utf8_lossy(&broken.1).contains("Decompilation error"), "the malformed body converted to an error, not a clean pack");
    let good = full_files.iter().find(|(p, _)| p.ends_with("Good.as")).expect("Good.as is written").clone();

    // Selecting only the good pack never adds the broken pack's file or an error.
    let good_only = root.join("good-only");
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&good_only, |p| p == "Good.as");
    assert_eq!((files, errors), (1, Vec::<String>::new()));
    assert_same_files("good-only filtered export", &collect(&good_only), std::slice::from_ref(&good));

    // Selecting the broken pack keeps its error comment: the fixture really is malformed.
    let broken_only = root.join("broken-only");
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&broken_only, |p| p == "Broken.as");
    assert_eq!((files, errors), (1, Vec::<String>::new()));
    let got = collect(&broken_only);
    assert!(String::from_utf8_lossy(&got[0].1).contains("Decompilation error"));

    // The AST hook surfaces the failed body as `Err` inside `PackAst`, without panicking.
    let (visits, errors) = Exporter::new(&swf).visit_script_asts(|_path, ast| match ast {
        ScriptAst::As3 { ast, .. } => ast.methods().filter(|(_, r)| r.is_err()).count(),
        ScriptAst::As2(_) => 0,
    });
    assert!(errors.is_empty(), "{errors:?}");
    let broken = visits.iter().find(|v| v.path == "Broken.as").expect("Broken.as visited");
    assert_eq!(broken.value, 1, "the malformed body is the one failed conversion");
    let good = visits.iter().find(|v| v.path == "Good.as").expect("Good.as visited");
    assert_eq!(good.value, 0);

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn heavy_filter_panic_has_the_whole_swf_outcome_shape() {
    let root = temp_root("heavy-filter-panic");
    let heavy = heavy_swf();
    let light = mixed_swf();
    write_fws(&heavy, &root.join("heavy.swf"));
    write_fws(&light, &root.join("light.swf"));
    let inputs = vec![
        BatchInput { input: root.join("heavy.swf"), key: "heavy".into() },
        BatchInput { input: root.join("light.swf"), key: "light".into() },
    ];
    let expected_light = as3_bytes(&light, |_| true);
    let mut reference: Option<(usize, Vec<String>, usize, Vec<String>)> = None;
    for threads in [1, 4] {
        let out = root.join(format!("out-{threads}"));
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let stats = batch::batch_filtered(&pool, &inputs, &out, false, |key, path| {
            if key == "heavy" && path == "Dup.as" {
                panic!("filter panic on {key}/{path}");
            }
            true
        });
        assert_eq!(stats.results.len(), 2);
        assert!(stats.results[0].method_bodies > 500, "workers {threads}: the heavy input is shard-eligible");
        let heavy_outcome = match &stats.results[0].outcome {
            Ok(o) => o,
            Err(e) => panic!("workers {threads}: heavy filter panic surfaced as outer Err({e:?}), expected Ok(BatchOutcome) like the whole-SWF path"),
        };
        assert_eq!(heavy_outcome.files, 0, "workers {threads}: no heavy pack is written");
        assert_eq!(heavy_outcome.errors, ["heavy: script selection failed"], "workers {threads}: heavy filter-panic error text");
        assert!(!out.join("heavy").exists(), "workers {threads}: the heavy output directory is not created");
        let light_outcome = stats.results[1].outcome.as_ref().expect("workers {threads}: the valid neighbor exports");
        assert!(light_outcome.errors.is_empty(), "workers {threads}: {:?}", light_outcome.errors);
        assert_eq!(light_outcome.files, expected_light.len());
        assert_same_files(&format!("workers {threads}: valid neighbor"), &collect(&out.join("light")), &expected_light);
        let shape = (heavy_outcome.files, heavy_outcome.errors.clone(), light_outcome.files, light_outcome.errors.clone());
        match &reference {
            Some(r) => assert_eq!(&shape, r, "workers {threads}: heavy and neighbor outcomes match 1T"),
            None => reference = Some(shape),
        }
        std::fs::remove_dir_all(&out).ok();
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn heavy_empty_selection_succeeds_on_one_and_four_workers() {
    let root = temp_root("heavy-empty");
    let heavy = heavy_swf();
    write_fws(&heavy, &root.join("heavy.swf"));
    let inputs = [BatchInput { input: root.join("heavy.swf"), key: "heavy".into() }];
    let mut reference: Option<(usize, Vec<String>)> = None;
    for threads in [1, 4] {
        let out = root.join(format!("out-{threads}"));
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let stats = batch::batch_filtered(&pool, &inputs, &out, false, |_, _| false);
        assert_eq!(stats.results.len(), 1);
        assert!(stats.results[0].method_bodies > 500, "workers {threads}: the heavy input is shard-eligible");
        assert_eq!(stats.prescan == Duration::ZERO, threads == 1, "workers {threads}: only the 1T pass has no prescan");
        let outcome = stats.results[0].outcome.as_ref().expect("workers {threads}: an empty selection still succeeds");
        assert_eq!(outcome.files, 0);
        assert!(outcome.errors.is_empty(), "workers {threads}: {:?}", outcome.errors);
        assert!(!out.join("heavy").exists(), "workers {threads}: an empty selection creates no output");
        let shape = (outcome.files, outcome.errors.clone());
        match &reference {
            Some(r) => assert_eq!(&shape, r, "workers {threads}: empty-selection outcomes match 1T"),
            None => reference = Some(shape),
        }
        std::fs::remove_dir_all(&out).ok();
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn an_as2_visitor_panic_is_isolated_and_stable_across_workers() {
    let mut swf = heavy_swf();
    add_as2_tag(&mut swf);
    let as2 = as2_names(&swf);
    assert_eq!(as2.len(), 1);
    let as2_path = as2[0].clone();
    let visitor = |path: &str, ast: ScriptAst<'_>| {
        if path == as2_path.as_str() {
            panic!("as2 visitor panic");
        }
        ast_summary(path, ast)
    };
    let (visits, errors) = Exporter::new(&swf).visit_script_asts(visitor);
    assert_eq!(errors, [format!("{as2_path}: decompilation error")]);
    assert_eq!(visits.iter().map(|v| v.path.clone()).collect::<Vec<_>>(), as3_paths(&swf), "the AS3 packs still visit and the AS2 script is skipped");
    let want_heavy = pair(&visits);

    let root = temp_root("as2-panic");
    write_fws(&swf, &root.join("as2.swf"));
    let light = mixed_swf();
    write_fws(&light, &root.join("light.swf"));
    std::fs::write(root.join("bad.swf"), b"not a SWF").unwrap();
    let inputs = vec![
        BatchInput { input: root.join("as2.swf"), key: "as2".into() },
        BatchInput { input: root.join("light.swf"), key: "light".into() },
        BatchInput { input: root.join("bad.swf"), key: "bad".into() },
    ];
    let want_light = pair(&Exporter::new(&light).visit_script_asts(ast_summary).0);
    let mut visits_ref: Option<(Vec<(String, String)>, Vec<(String, String)>)> = None;
    let mut errors_ref: Option<(Vec<String>, Option<String>)> = None;
    for threads in [1, 4] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let stats = batch::batch_visit_asts(&pool, &inputs, false, |key, path, ast| {
            if key == "as2" && path == as2_path.as_str() {
                panic!("as2 visitor panic");
            }
            ast_summary(path, ast)
        });
        assert_eq!(stats.visits.len(), inputs.len());
        assert_eq!(pair(&stats.visits[0]), want_heavy, "workers {threads}: the AS3 packs still visit and the AS2 script is skipped");
        assert_eq!(pair(&stats.visits[1]), want_light, "workers {threads}: the valid neighbor is unaffected");
        assert!(stats.visits[2].is_empty());
        let heavy_outcome = stats.batch.results[0].outcome.as_ref().expect("workers {threads}: the panicking input still finishes");
        assert_eq!(heavy_outcome.files, 0);
        assert_eq!(heavy_outcome.errors, [format!("{as2_path}: decompilation error")], "workers {threads}: the AS2 panic is isolated");
        let light_outcome = stats.batch.results[1].outcome.as_ref().expect("workers {threads}: the neighbor finishes");
        assert!(light_outcome.errors.is_empty() && light_outcome.files == 0);
        assert!(stats.batch.results[2].outcome.is_err());
        let got = (pair(&stats.visits[0]), pair(&stats.visits[1]));
        let got_errors = (heavy_outcome.errors.clone(), stats.batch.results[2].outcome.as_ref().err().cloned());
        match &visits_ref {
            Some(r) => assert_eq!(&got, r, "workers {threads}: visits are stable across worker counts"),
            None => visits_ref = Some(got),
        }
        match &errors_ref {
            Some(r) => assert_eq!(&got_errors, r, "workers {threads}: errors are stable across worker counts"),
            None => errors_ref = Some(got_errors),
        }
    }
    assert!(visits_ref.is_some() && errors_ref.is_some());
    let names: Vec<String> = collect(&root).into_iter().map(|(p, _)| p).collect();
    assert_eq!(names, ["as2.swf", "bad.swf", "light.swf"], "the visitor batch wrote nothing");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn selective_exports_keep_the_full_plan_directory_spelling() {
    let root = temp_root("path-spelling");

    // Direct exporter: the full plan renders `Foo/X/A.as` before `foo/Y/B.as`. Selecting B
    // must keep the physical path the full export created for it on this volume; C is the
    // same-fold child under a distinct sensitive parent.
    let swf = path_collision_swf();
    let full = root.join("direct-full");
    let full_calls = Mutex::new(Vec::new());
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&full, |p| {
        full_calls.lock().unwrap().push(p.to_string());
        true
    });
    assert!(errors.is_empty(), "{errors:?}");
    let full_files = collect(&full);
    assert_eq!(files, full_files.len());
    let plan = full_calls.into_inner().unwrap();
    assert_eq!(plan, ["Foo/X/A.as", "foo/Y/B.as", "foo/x/C.as", "script_0.as"], "the filter sees the logical serial plan: {plan:?}");
    let expected_b = selected_physical(&full_files, "foo/Y/B.as");
    assert_eq!(expected_b.len(), 1, "the full tree has exactly the B entry: {full_files:?}");
    let subset_b = root.join("direct-subset-b");
    let subset_b_calls = Mutex::new(Vec::new());
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&subset_b, |p| {
        subset_b_calls.lock().unwrap().push(p.to_string());
        p == "foo/Y/B.as"
    });
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(files, 1);
    assert_eq!(&subset_b_calls.into_inner().unwrap(), &plan, "the filter sees logical paths, not physical spelling");
    assert_same_files("direct nested subset keeps the full physical path", &collect(&subset_b), &expected_b);
    let expected_c = selected_physical(&full_files, "foo/x/C.as");
    assert_eq!(expected_c.len(), 1, "the full tree has exactly the C entry: {full_files:?}");
    let subset_c = root.join("direct-subset-c");
    let subset_c_calls = Mutex::new(Vec::new());
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&subset_c, |p| {
        subset_c_calls.lock().unwrap().push(p.to_string());
        p == "foo/x/C.as"
    });
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(files, 1);
    assert_eq!(&subset_c_calls.into_inner().unwrap(), &plan, "the filter sees logical paths, not physical spelling");
    assert_same_files("direct same-fold-child subset keeps the full physical path", &collect(&subset_c), &expected_c);

    // Batch: the same nested collision at the head of a sharding-eligible plan, on 1 and 4 workers.
    let heavy = heavy_collision_swf();
    write_fws(&heavy, &root.join("heavy.swf"));
    let heavy_full = root.join("heavy-full");
    let heavy_calls = Mutex::new(Vec::new());
    let (files, errors) = Exporter::new(&heavy).write_scripts_filtered(&heavy_full, |p| {
        heavy_calls.lock().unwrap().push(p.to_string());
        true
    });
    assert!(errors.is_empty(), "{errors:?}");
    let heavy_files = collect(&heavy_full);
    assert_eq!(files, heavy_files.len());
    let heavy_plan = heavy_calls.into_inner().unwrap();
    let first: Vec<&str> = heavy_plan[..4].iter().map(String::as_str).collect();
    assert_eq!(first, ["Foo/X/A.as", "foo/Y/B.as", "foo/x/C.as", "Dup3.as"], "the heavy plan keeps the nested collisions first: {heavy_plan:?}");
    let heavy_b = selected_physical(&heavy_files, "foo/Y/B.as");
    assert_eq!(heavy_b.len(), 1, "the heavy full tree has exactly the B entry");
    let heavy_c = selected_physical(&heavy_files, "foo/x/C.as");
    assert_eq!(heavy_c.len(), 1, "the heavy full tree has exactly the C entry");
    let mut heavy_expected = heavy_b;
    heavy_expected.extend(heavy_c);
    heavy_expected.sort();
    assert_eq!(heavy_expected.len(), 2, "the heavy full tree has exactly the selected entries");

    let inputs = [BatchInput { input: root.join("heavy.swf"), key: "heavy".into() }];
    for threads in [1, 4] {
        let out = root.join(format!("heavy-out-{threads}"));
        let calls = Mutex::new(Vec::new());
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let stats = batch::batch_filtered(&pool, &inputs, &out, false, |key, path| {
            calls.lock().unwrap().push((key.to_string(), path.to_string()));
            key == "heavy" && (path == "foo/Y/B.as" || path == "foo/x/C.as")
        });
        assert_eq!(stats.results.len(), 1);
        assert!(stats.results[0].method_bodies > 500, "workers {threads}: the heavy input is shard-eligible");
        let outcome = stats.results[0].outcome.as_ref().expect("workers {threads}: the selected pack exports");
        assert!(outcome.errors.is_empty(), "workers {threads}: {:?}", outcome.errors);
        assert_eq!(outcome.files, 2);
        assert_same_files(&format!("workers {threads}: heavy nested subset keeps the full physical paths"), &collect(&out.join("heavy")), &heavy_expected);
        let mut seen: Vec<String> = calls.into_inner().unwrap().into_iter().map(|(_, path)| path).collect();
        seen.sort();
        let mut plan_sorted = heavy_plan.clone();
        plan_sorted.sort();
        assert_eq!(seen, plan_sorted, "workers {threads}: the filter sees the full logical plan");
        std::fs::remove_dir_all(&out).ok();
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn selective_export_rejects_identifier_order_sensitive_abc_before_filter_or_writes() {
    let root = temp_root("order-guard");
    let swf = guard_swf(2, 1);

    // Serial rendering keeps the legacy order: First prints Embed$0-2 as `Embed`, so the
    // following Embed$0-1 class is printed as `Embed_2` and its pack is Embed_2.as.
    let (serial, _) = Exporter::new(&swf).as3_pack_sources(false, false);
    let embed = serial
        .iter()
        .find(|(p, _)| p == "Embed_2.as")
        .unwrap_or_else(|| panic!("serial pack list lacks Embed_2.as: {:?}", serial.iter().map(|(p, _)| p).collect::<Vec<_>>()));
    assert!(embed.1.contains("class Embed_2"), "serial Embed_2 source: {}", embed.1);
    assert!(!serial.iter().any(|(p, _)| p == "Embed.as"), "serial must not use the pre-render spelling");

    let expected = "AS3 selective export requires order-independent identifiers (ABC 0)".to_string();
    let calls = Mutex::new(Vec::new());
    let direct = root.join("direct");
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&direct, |p| {
        calls.lock().unwrap().push(p.to_string());
        true
    });
    assert_eq!(files, 0, "a rejected ABC writes no selected files");
    assert_eq!(errors, vec![expected.clone()], "the direct rejection is deterministic");
    assert!(calls.into_inner().unwrap().is_empty(), "the Stage 1 guard must run before the predicate");
    assert!(!direct.exists(), "a rejected ABC creates no output directory");

    // Batch 1T/4T: light and heavy variants of the rejected ABC plus a valid neighbor. The
    // 561-body variant is over the sharding threshold, so 4T exercises the batch fallback.
    let light = guard_swf(2, 1);
    let heavy = guard_swf(40, 12);
    let ok = mixed_swf();
    write_fws(&light, &root.join("light.swf"));
    write_fws(&heavy, &root.join("heavy.swf"));
    write_fws(&ok, &root.join("ok.swf"));
    let inputs = vec![
        BatchInput { input: root.join("light.swf"), key: "light-bad".into() },
        BatchInput { input: root.join("heavy.swf"), key: "heavy-bad".into() },
        BatchInput { input: root.join("ok.swf"), key: "ok".into() },
    ];
    let expected_ok = as3_bytes(&ok, |_| true);
    let mut ok_files_ref: Option<Vec<(String, Vec<u8>)>> = None;
    for threads in [1, 4] {
        let calls = Mutex::new(Vec::new());
        let out = root.join(format!("out-{threads}"));
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let stats = batch::batch_filtered(&pool, &inputs, &out, false, |key, path| {
            calls.lock().unwrap().push((key.to_string(), path.to_string()));
            true
        });
        assert_eq!(stats.results.len(), inputs.len());
        assert!(stats.results[1].method_bodies > 500, "workers {threads}: the heavy guard input is over the sharding threshold");
        for i in 0..2 {
            let outcome = stats.results[i].outcome.as_ref().unwrap_or_else(|e| panic!("workers {threads}: rejected input {i} surfaced as outer Err({e:?}); expected Ok(BatchOutcome)"));
            assert_eq!(outcome.files, 0, "workers {threads}: rejected input {i} wrote files");
            assert_eq!(outcome.errors, vec![expected.clone()], "workers {threads}: rejected input {i}: {:?}", outcome.errors);
            assert!(!out.join(inputs[i].key.as_str()).exists(), "workers {threads}: rejected input {i} created an output directory");
        }
        let ok_outcome = stats.results[2].outcome.as_ref().expect("the valid neighbor exports");
        assert!(ok_outcome.errors.is_empty(), "workers {threads}: {:?}", ok_outcome.errors);
        assert_eq!(ok_outcome.files, expected_ok.len());
        let ok_files = collect(&out.join("ok"));
        assert_same_files(&format!("workers {threads}: valid neighbor"), &ok_files, &expected_ok);
        let calls = calls.into_inner().unwrap();
        assert!(!calls.iter().any(|(key, _)| key == "light-bad" || key == "heavy-bad"), "workers {threads}: the predicate ran for a rejected input: {calls:?}");
        assert!(calls.iter().any(|(key, _)| key == "ok"), "workers {threads}: the predicate ran for the valid neighbor");
        match &ok_files_ref {
            Some(r) => assert_same_files(&format!("workers {threads}: neighbor vs 1T"), &ok_files, r),
            None => ok_files_ref = Some(ok_files),
        }
        std::fs::remove_dir_all(&out).ok();
    }
    assert!(ok_files_ref.is_some());
    std::fs::remove_dir_all(&root).ok();
}

/// A body built from p-code text, keeping `body_of` consistent so `assemble_method` finds it.
fn add_assembled(abc: &mut Abc, code: &str) -> usize {
    let method = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    let body = abc.bodies.len();
    abc.bodies.push(MethodBody { method, max_stack: 3, max_regs: 2, init_scope_depth: 0, max_scope_depth: 1, code: vec![0x47], exceptions: vec![], traits: vec![] });
    abc.body_of.push(Some(body));
    lumen::abc::asm::assemble_method(abc, method, None, code).unwrap();
    method
}

/// Script 0 is a two-slot multi-definition script: the packs never render its slot declarations,
/// and its initializer moves a closure-holding value whose body reads `Embed$9-1`. Script 1 is
/// one class named `Embed$9-2`. Both names share the `Embed` stem, so the first allocation wins
/// the plain spelling: a probe print of the moved value during script 0's inspection would make
/// script 1's pack `Embed_2.as` where the serial export writes `Embed.as`.
fn probe_pool_swf() -> Swf {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let pkg = ns(&mut abc, PACKAGE, "");
    let s0 = qname(&mut abc, pkg, "s0");
    let s1 = qname(&mut abc, pkg, "s1");
    let init = add_assembled(&mut abc, "getlocal0\npushscope\ngetglobalscope\nnewfunction 1\nsetslot 1\ngetglobalscope\npushbyte 0\nsetslot 2\nreturnvoid");
    let _closure = add_assembled(&mut abc, "getlocal0\npushscope\ngetlocal0\ngetproperty QName(PackageNamespace(\"\"),\"Embed$9-1\")\nreturnvalue");
    abc.scripts.push(Script {
        init,
        traits: vec![
            Trait { name: s0, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
            Trait { name: s1, attrs: 0, data: TraitData::Slot { slot_id: 1, type_name: 0, value: None }, metadata: vec![] },
        ],
    });

    let class_init = add_body(&mut abc, NORMAL_BODY.to_vec());
    let iinit = add_body(&mut abc, NORMAL_BODY.to_vec());
    let cinit = add_body(&mut abc, NORMAL_BODY.to_vec());
    let embed_class = qname(&mut abc, pkg, "Embed$9-2");
    let class = abc.instances.len();
    abc.instances.push(Instance { name: embed_class, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] });
    abc.classes.push(Class { cinit, traits: vec![] });
    abc.scripts.push(Script { init: class_init, traits: vec![Trait { name: embed_class, attrs: 0, data: TraitData::Class { slot_id: 0, class }, metadata: vec![] }] });

    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &abc);
    swf
}

/// The AST visit must reproduce the serial export's paths and sources even when the opt-in
/// initializer probe prints a moved value on a throwaway writer: the probe resolves names through
/// the shared identifier pool, so without isolating the pool its embed allocations reorder the
/// shared stem and the later pack's path leaves the serial order. The fixture is fully in
/// memory; the colliding embed stems also keep the selective guard fail-closed.
#[test]
fn visit_paths_and_sources_stay_on_the_serial_order_despite_initializer_probes() {
    let swf = probe_pool_swf();
    let serial = Exporter::new(&swf).as3_pack_sources(false, false).0;
    assert_eq!(serial.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(), vec!["script_0.as", "Embed.as"], "the serial order allocates the shared Embed stem for the class first");

    let (visits, errors) = Exporter::new(&swf).visit_script_asts(|_path, ast| match ast {
        ScriptAst::As3 { ctx, pack, ast } => {
            let (closures, moved) = (ast.closures().len(), ast.declaration_initializers().count());
            let (_, source) = lumen::abc::decomp::script::pack_source_with_ast(ctx, pack, |_| std::ops::ControlFlow::Continue(()));
            (closures, moved, source.unwrap())
        }
        ScriptAst::As2(_) => (0, 0, String::new()),
    });
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        visits.iter().map(|v| v.path.as_str()).collect::<Vec<_>>(),
        serial.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        "visited paths follow the serial order"
    );
    let visited_sources: Vec<&str> = visits.iter().map(|v| v.value.2.as_str()).collect();
    let serial_sources: Vec<&str> = serial.iter().map(|(_, s)| s.as_str()).collect();
    assert_eq!(visited_sources, serial_sources, "sources rendered through the inspection hooks match the serial export");
    assert_eq!(visits[0].value.0, 1, "the moved closure is reported through the probe");
    assert_eq!(visits[0].value.1, 1, "the moved declaration initializer is reported");

    // The embed stems collide, so the selective guard still refuses the ABC: fail-closed, before
    // the filter and before any write, and without guessing which selection would be safe.
    let target = std::env::temp_dir().join(format!("lumen-probe-guard-{}", std::process::id()));
    std::fs::remove_dir_all(&target).ok();
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&target, |_| true);
    assert_eq!(files, 0);
    assert_eq!(errors, vec!["AS3 selective export requires order-independent identifiers (ABC 0)".to_string()]);
    assert!(!target.exists(), "a rejected ABC creates no output directory");
}

#[test]
fn inspect_as3_serial_and_big_stack_pool_produce_identical_multi_abc_reports() {
    use lumen::export::inspection::{Coverage, PackStatus, Selection};
    let mut swf = heavy_swf();
    // A genuine second DoABC2 tag: the fixture has two distinct parsed ABCs, not one.
    add_abc_tag(&mut swf, 1, &synth_abc(1, &["OtherA", "OtherB"], 1, None));
    let expected_paths = as3_paths(&swf);
    assert!(expected_paths.len() > 40, "the two-ABC plan carries both ABCs' packs: {}", expected_paths.len());

    let serial = Exporter::new(&swf).inspect_as3(|_| Selection::All, |pv, _| pv.path().map(str::to_owned));
    let pool = lumen::abc::decomp::pool::BigStackPool::new(1, 32 << 20).expect("pool");
    let pooled = pool.install(|| {
        Exporter::new(&swf).inspect_as3(|_| Selection::All, |pv, _| pv.path().map(str::to_owned))
    });

    // Both ABCs are present and every pack is genuinely selected and visited with a path.
    assert_eq!(serial.abcs.len(), 2, "two DoABC2 tags are in the manifest");
    assert_eq!(pooled.abcs.len(), 2);
    assert_eq!(serial.packs.len(), expected_paths.len());
    assert_eq!(pooled.packs.len(), expected_paths.len());
    assert_eq!(serial.abcs[0].packs + serial.abcs[1].packs, expected_paths.len());
    assert!(serial.abcs.iter().all(|a| a.parse_ok && a.coverage == Coverage::Complete));
    assert_eq!(serial.inventory_coverage, Coverage::Complete);
    assert_eq!(serial.ast_coverage, Coverage::Complete);

    let serial_values: Vec<Option<String>> = serial.packs.iter().map(|p| p.value.clone().flatten()).collect();
    let pooled_values: Vec<Option<String>> = pooled.packs.iter().map(|p| p.value.clone().flatten()).collect();
    assert_eq!(serial_values, pooled_values, "callback payloads match");
    let callback_paths: Vec<String> = serial_values.iter().map(|v| v.clone().expect("every selected pack hands its path to the callback")).collect();
    assert_eq!(callback_paths, expected_paths, "callback paths follow the serial export paths");
    for (i, p) in serial.packs.iter().enumerate() {
        assert_eq!(p.path, serial_values[i], "pack {i} report path matches its callback path");
        assert_eq!(p.status, PackStatus::Done, "pack {i} selected and visited");
        assert_eq!(p.ast_coverage, Coverage::Complete, "pack {i} coverage");
    }
    for (i, p) in pooled.packs.iter().enumerate() {
        assert_eq!(p.path, pooled_values[i], "pooled pack {i} report path matches its callback path");
        assert_eq!(p.status, PackStatus::Done, "pooled pack {i} selected and visited");
        assert_eq!(p.ast_coverage, Coverage::Complete, "pooled pack {i} coverage");
    }

    // Selected states, coverages, stats and diagnostics are compared field by field, not
    // merely by empty diagnostics: stats must show real conversion work over both ABCs.
    assert_eq!(
        serial.packs.iter().map(|p| (p.id.abc_ordinal(), p.id.script(), p.id.pack(), p.path.clone(), p.status, p.ast_coverage, p.value.clone())).collect::<Vec<_>>(),
        pooled.packs.iter().map(|p| (p.id.abc_ordinal(), p.id.script(), p.id.pack(), p.path.clone(), p.status, p.ast_coverage, p.value.clone())).collect::<Vec<_>>(),
        "pack reports match pack for pack"
    );
    assert_eq!(
        serial.abcs.iter().map(|a| (a.abc.ordinal, a.parse_ok, a.scripts, a.packs, a.coverage)).collect::<Vec<_>>(),
        pooled.abcs.iter().map(|a| (a.abc.ordinal, a.parse_ok, a.scripts, a.packs, a.coverage)).collect::<Vec<_>>(),
        "ABC manifest counts match"
    );
    assert_eq!(serial.inventory_coverage, pooled.inventory_coverage);
    assert_eq!(serial.ast_coverage, pooled.ast_coverage);
    assert_eq!(serial.stats, pooled.stats, "stats match");
    let stats = serial.stats.expect("the inspected report carries stats");
    assert_eq!((stats.rounds.input_reads, stats.rounds.swf_parses, stats.rounds.abc_parses), (0, 0, 2), "the driver reads no file and decodes both ABCs once");
    assert!(stats.conversions.counts.roots > 0, "root conversions were observed: {:?}", stats);
    assert_eq!(stats.conversions.unmeasured_packs, 0, "no pack panicked");
    assert!(serial.diagnostics.is_empty(), "{:?}", serial.diagnostics);
    assert!(pooled.diagnostics.is_empty(), "{:?}", pooled.diagnostics);
}
