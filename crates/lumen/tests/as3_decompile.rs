//! AS3 decompiler expectations, scored against our port.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use lumen::abc::decomp::ctx::{Config, Ctx};
use lumen::abc::decomp::index::AbcIndex;
use lumen::abc::decomp::method::{self, ConvertData, MethodReq};
use lumen::abc::decomp::writer::Writer;
use lumen::abc::{scripts, tag_abc, Abc, TraitData};

/// `ActionScriptTestBase.cleanPCode`.
fn clean(s: &str) -> String {
    let s = s.replace('\t', "   ");
    let s = s.trim();
    let mut out = String::new();
    let mut lines: Vec<&str> = Vec::new();
    for l in s.split(['\r', '\n']) {
        let t = l.trim_matches(' ');
        if !t.is_empty() || lines.is_empty() {
            lines.push(t);
        }
    }
    let joined = lines.join("\n");
    let mut prev_space = false;
    for c in joined.trim().chars() {
        if c == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        out.push(c);
    }
    let mut res = String::new();
    let cs: Vec<char> = out.trim().chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '#' && i + 1 < cs.len() && cs[i + 1].is_ascii_digit() {
            res.push_str("#_");
            i += 1;
            while i < cs.len() && cs[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }
        res.push(cs[i]);
        i += 1;
    }
    res
}

/// Serializes the process-global panic hook between the ignored corpus tests so they never
/// install or restore each other's hook concurrently.
static PANIC_HOOK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Saves the process panic hook and restores it on drop, including panic unwinds.
struct PanicHookGuard {
    previous: Option<Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>>,
}

impl PanicHookGuard {
    fn silence() -> Self {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        Self { previous: Some(previous) }
    }
}

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            std::panic::set_hook(previous);
        }
    }
}

/// Per-case pass/fail accounting. Every attempted case counts in `total`, including a missing
/// SWF/ABC or method, so the final assertion can print the complete failure list.
struct Tally {
    pass: usize,
    total: usize,
    failures: Vec<String>,
}

impl Tally {
    fn new() -> Self {
        Self { pass: 0, total: 0, failures: Vec::new() }
    }

    fn record(&mut self, ok: bool, label: &str, reason: Option<&str>) {
        self.total += 1;
        if ok {
            self.pass += 1;
        } else {
            let mut line = label.to_string();
            if let Some(reason) = reason.filter(|r| !r.is_empty()) {
                line.push_str(": ");
                line.push_str(reason);
            }
            self.failures.push(line);
        }
    }

    fn failure_message(&self, title: &str, report: &std::path::Path) -> String {
        let mut msg = format!(
            "{title}: {}/{} pass, {} failed (report: {})",
            self.pass,
            self.total,
            self.failures.len(),
            report.display()
        );
        for failure in &self.failures {
            msg.push_str("\n  FAIL ");
            msg.push_str(failure);
        }
        msg
    }
}

fn load_swf_abcs(root: &Path, rel: &str) -> Result<(lumen::Swf, Vec<Abc>), String> {
    let path = root.join(rel);
    let data = std::fs::read(&path).map_err(|e| format!("SWF read failed ({}): {e}", path.display()))?;
    let swf = lumen::Swf::parse(&data).map_err(|e| format!("SWF parse failed ({}): {e}", path.display()))?;
    let mut abcs = Vec::new();
    let mut errors = Vec::new();
    swf.walk(|_, t| {
        if let Some((data, _)) = tag_abc(t) {
            match Abc::parse(data) {
                Ok(abc) => abcs.push(abc),
                Err(e) => errors.push(format!("ABC parse failed ({}): {e}", path.display())),
            }
        }
    });
    if errors.is_empty() {
        Ok((swf, abcs))
    } else {
        Err(errors.join("; "))
    }
}

struct Case {
    suite: String,
    swf: String,
    method: String,
    is_static: bool,
    expected: String,
}

fn cases() -> Vec<Case> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/as3_decompile.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .map(|c| Case {
            suite: c["suite"].as_str().unwrap().into(),
            swf: c["swf"].as_str().unwrap().into(),
            method: c["method"].as_str().unwrap().into(),
            is_static: c["static"].as_bool().unwrap(),
            expected: c["expected"].as_str().unwrap().into(),
        })
        .collect()
}

fn decompile(abcs: &[Abc], index: &std::sync::Arc<AbcIndex>, version: u8, method_name: &str, is_static: bool) -> Option<String> {
    let class_name = format!("{}{}", method_name[..1].to_uppercase(), &method_name[1..]);
    for abc in abcs {
        for e in scripts::entries(abc) {
            if e.package != "tests" || e.name != class_name {
                continue;
            }
            let ci = scripts::class_of(abc, &e)?;
            let inst = &abc.instances[ci];
            let cfg = Config { deobfuscate: method_name.to_lowercase().contains("obfus"), ..Config::testing() };
            let mut ctx = Ctx::new(abc, cfg).with_index(index.clone());
            ctx.swf_version = version;
            let run = inst.traits.iter().find_map(|t| match t.data {
                TraitData::Method { method, .. } | TraitData::Getter { method, .. } | TraitData::Setter { method, .. } if ctx.names().name(t.name, &[], true, true) == "run" => Some(method),
                _ => None,
            })?;
            let mut req = MethodReq::new(run);
            req.is_static = is_static;
            req.script_index = e.script as i32;
            req.class_index = ci as i32;
            req.init_traits = Some(&inst.traits);
            req.path = "run".into();
            let mut cd = ConvertData::default();
            let seen = HashSet::new();
            let conv = match method::convert(&ctx, &req, &mut cd, &seen) {
                Ok(c) => c,
                Err(e) => return Some(format!("ERROR: {e}")),
            };
            let mut w = Writer::new();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| method::to_source(&ctx, &req, &conv, &seen, -1, &mut w)));
            if r.is_err() {
                return Some("ERROR: print panic".into());
            }
            return Some(w.finish());
        }
    }
    None
}

/// Optional external corpus test: requires `../../corpus/libsrc/ffdec_lib` (`ffdec_lib`
/// testdata) and is ignored by default; opt in with `cargo test ... -- --ignored` when the
/// corpus is present. When it runs, an absent corpus is a failure, not a silent return.
#[test]
#[ignore = "requires optional external corpus ../../corpus/libsrc/ffdec_lib; run with --ignored when present"]
fn as3_decompile_fixtures() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/libsrc/ffdec_lib");
    assert!(
        root.is_dir(),
        "optional external test corpus not found at {} (run with --ignored only when the corpus is present)",
        root.display()
    );
    let _hook_lock = PANIC_HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hook = if std::env::var("AS3_DEBUG").is_err() {
        Some(PanicHookGuard::silence())
    } else {
        None
    };
    let filter = std::env::var("AS3_CASE").ok();
    let mut swfs: HashMap<String, Result<(lumen::Swf, Vec<Abc>), String>> = HashMap::new();
    let mut indexes: HashMap<String, std::sync::Arc<AbcIndex>> = HashMap::new();
    let mut tally = Tally::new();
    let mut selected = 0usize;
    let mut report = String::new();
    for c in cases() {
        if let Some(f) = &filter {
            if !c.method.contains(f.as_str()) {
                continue;
            }
        }
        selected += 1;
        if !swfs.contains_key(&c.swf) {
            swfs.insert(c.swf.clone(), load_swf_abcs(&root, &c.swf));
        }
        let entry = match swfs.get(&c.swf).expect("SWF loading entry is inserted above") {
            Ok(entry) => entry,
            Err(err) => {
                let label = format!("{} {} [{}]", c.suite, c.method, c.swf);
                tally.record(false, &label, Some(err));
                report.push_str(&format!("=== FAIL {} {} [{}]\n--- error\n{}\n", c.suite, c.method, c.swf, err));
                continue;
            }
        };
        let index = indexes
            .entry(c.swf.clone())
            .or_insert_with(|| {
                let refs: Vec<&Abc> = entry.1.iter().collect();
                AbcIndex::for_abcs(&refs)
            })
            .clone();
        let actual = decompile(&entry.1, &index, entry.0.header.version, &c.method, c.is_static)
            .unwrap_or_else(|| "NOT FOUND".into());
        let ok = clean(&actual) == clean(&c.expected);
        let label = format!("{} {} [{}]", c.suite, c.method, c.swf);
        let reason = if ok {
            None
        } else if actual == "NOT FOUND" {
            Some("method/class not found in SWF ABCs")
        } else {
            Some("output mismatch (see report)")
        };
        tally.record(ok, &label, reason);
        report.push_str(&format!("=== {} {} {}\n", if ok { "PASS" } else { "FAIL" }, c.suite, c.method));
        if !ok {
            report.push_str("--- expected\n");
            report.push_str(&clean(&c.expected));
            report.push_str("\n--- actual\n");
            report.push_str(&clean(&actual));
            report.push('\n');
        }
    }
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("as3_decompile_report.txt");
    std::fs::write(&out, &report).unwrap();
    // Restore the previous panic hook before asserting so a failing test's panic is visible.
    drop(hook);
    eprintln!(
        "AS3 decompile fixtures: {}/{} pass (report: {})",
        tally.pass,
        tally.total,
        out.display()
    );
    let msg = tally.failure_message("AS3 decompile fixtures", &out);
    assert!(
        selected > 0,
        "AS3 decompile fixtures: no case selected (AS3_CASE filter or empty fixture list); report: {}",
        out.display()
    );
    assert_eq!(tally.pass, tally.total, "{msg}");
}

/// Whole-class expectations (`ActionScript3ClassTest`). Optional external corpus test, ignored
/// by default; when run, a missing corpus or no selected case is a failure.
#[test]
#[ignore = "requires optional external corpus ../../corpus/libsrc/ffdec_lib; run with --ignored when present"]
fn as3_class_fixtures() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/libsrc/ffdec_lib");
    assert!(
        root.is_dir(),
        "optional external test corpus not found at {} (run with --ignored only when the corpus is present)",
        root.display()
    );
    let _hook_lock = PANIC_HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/as3_classes.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    let filter = std::env::var("AS3_CASE").ok();
    let mut swfs: HashMap<String, Result<(lumen::Swf, Vec<Abc>), String>> = HashMap::new();
    let mut tally = Tally::new();
    let mut selected = 0usize;
    let mut report = String::new();
    for c in v.as_array().unwrap() {
        let (swf_path, path, expected) = (c["swf"].as_str().unwrap(), c["path"].as_str().unwrap(), c["expected"].as_str().unwrap());
        if filter.as_ref().is_some_and(|f| !path.contains(f.as_str())) {
            continue;
        }
        selected += 1;
        if !swfs.contains_key(swf_path) {
            swfs.insert(swf_path.to_string(), load_swf_abcs(&root, swf_path));
        }
        let (swf, abcs) = match swfs.get(swf_path).expect("SWF loading entry is inserted above") {
            Ok(entry) => entry,
            Err(err) => {
                let label = format!("{path} [{swf_path}]");
                tally.record(false, &label, Some(err));
                report.push_str(&format!("=== FAIL {path} [{swf_path}]\n--- error\n{err}\n"));
                continue;
            }
        };
        let index = AbcIndex::for_abcs(&abcs.iter().collect::<Vec<_>>());
        let mut actual = "NOT FOUND".to_string();
        for abc in abcs {
            if let Some(e) = scripts::entries(abc).into_iter().find(|e| e.full_name() == path) {
                actual = lumen::abc::decomp::entry_source_with(&index, abc, &e, &lumen::abc::decomp::SwfContext::of(swf), Config::testing());
                break;
            }
        }
        let ok = clean(&actual) == clean(expected);
        let label = format!("{path} [{swf_path}]");
        let reason = if ok {
            None
        } else if actual == "NOT FOUND" {
            Some("class/script entry not found in SWF ABCs")
        } else {
            Some("output mismatch (see report)")
        };
        tally.record(ok, &label, reason);
        report.push_str(&format!("=== {} {}\n", if ok { "PASS" } else { "FAIL" }, path));
        if !ok {
            report.push_str(&format!("--- expected\n{}\n--- actual\n{}\n", clean(expected), clean(&actual)));
        }
    }
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("as3_class_report.txt");
    std::fs::write(&out, &report).unwrap();
    eprintln!(
        "AS3 class fixtures: {}/{} pass (report: {})",
        tally.pass,
        tally.total,
        out.display()
    );
    let msg = tally.failure_message("AS3 class fixtures", &out);
    assert!(
        selected > 0,
        "AS3 class fixtures: no case selected (AS3_CASE filter or empty fixture list); report: {}",
        out.display()
    );
    assert_eq!(tally.pass, tally.total, "{msg}");
}

/// Dependency-free check that a missing SWF load is fallible and enters both `total` and the
/// failure list (the same accounting used when the external corpus is partially missing).
#[test]
fn missing_swf_counts_as_one_failure_not_a_skip() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut tally = Tally::new();
    let res = load_swf_abcs(&root, "definitely-missing.swf");
    assert!(res.is_err(), "a missing SWF must be a typed load error");
    tally.record(res.is_ok(), "missing case", res.as_ref().err().map(String::as_str));
    assert_eq!((tally.pass, tally.total, tally.failures.len()), (0, 1, 1));
    let msg = tally.failure_message("missing SWF helper", Path::new("report.txt"));
    assert!(msg.contains("0/1 pass, 1 failed"), "{msg}");
    assert!(msg.contains("missing case:"), "{msg}");
    assert!(msg.contains("definitely-missing.swf"), "{msg}");
}

/// A corrupt ABC may declare more optionals than parameters (option_count > param_count);
/// the decompiler must clamp instead of relying on wrap-around arithmetic: no panic in any
/// profile, and the defaults that do exist attach to the trailing parameters in order.
#[test]
fn corrupt_optional_count_clamps_instead_of_overflowing() {
    use lumen::abc::decomp::ctx::Config as Cfg2;

    // One package function `f(a:*, b:*)` with TWO parameters but THREE declared optionals.
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let pkg = lumen::abc::pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let fname = lumen::abc::pool::qname(&mut abc, pkg, "f");
    let public = lumen::abc::pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let int_t = lumen::abc::pool::qname(&mut abc, public, "int");
    // Build pool entries first (they take &mut abc), then assemble the method.
    let defaults = [3, 2, 1].map(|v| lumen::abc::pool::int_id(&mut abc, v));
    let f = abc.methods.len();
    abc.methods.push(lumen::abc::MethodInfo {
        param_types: vec![0, 0],
        return_type: int_t,
        name: 0,
        // Three optionals (3, 2, 1) against two parameters: the corrupt shape that used to
        // underflow `n - optional.len()`.
        flags: lumen::abc::method_flags::HAS_OPTIONAL,
        optional: defaults.iter().map(|&index| lumen::abc::ValueKind { index, kind: 0x03 }).collect(),
        param_names: vec![],
    });
    let body = lumen::abc::MethodBody {
        method: f,
        max_stack: 1,
        max_regs: 1,
        init_scope_depth: 0,
        max_scope_depth: 1,
        code: vec![0xD0, 0x30, 0x47], // getlocal0; pushscope; returnvoid
        exceptions: vec![],
        traits: vec![],
    };
    abc.bodies.push(body);
    abc.body_of.push(Some(0));
    let class_init = abc.methods.len();
    abc.body_of.push(None);
    abc.methods.push(lumen::abc::MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    let holder = lumen::abc::pool::qname(&mut abc, pkg, "Holder");
    abc.instances.push(lumen::abc::Instance {
        name: holder,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit: class_init,
        traits: vec![lumen::abc::Trait { name: fname, attrs: 0, data: lumen::abc::TraitData::Method { disp_id: 0, method: f }, metadata: vec![] }],
    });
    abc.classes.push(lumen::abc::Class { cinit: class_init, traits: vec![] });
    let script_init = abc.methods.len();
    abc.methods.push(lumen::abc::MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    abc.bodies.push(lumen::abc::MethodBody { method: script_init, max_stack: 1, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code: vec![0xD0, 0x30, 0x47], exceptions: vec![], traits: vec![] });
    abc.body_of.push(Some(1));
    abc.scripts.push(lumen::abc::Script {
        init: script_init,
        traits: vec![lumen::abc::Trait {
            name: holder,
            attrs: 0,
            data: lumen::abc::TraitData::Class { slot_id: 1, class: 0 },
            metadata: vec![],
        }],
    });

    let mut swf = lumen::Swf::new(
        10,
        lumen::types::Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        vec![lumen::tags::Tag::new(lumen::tags::code::SHOW_FRAME, vec![]), lumen::tags::Tag::new(lumen::tags::code::END, vec![])],
    );
    let tag_body = [0u32.to_le_bytes().to_vec(), b"corrupt\0".to_vec(), abc.to_bytes()].concat();
    let at = swf.timeline.tags.iter().position(|t| t.code == lumen::tags::code::END).unwrap();
    swf.insert_tag(&[at], lumen::tags::Tag::new(lumen::tags::code::DO_ABC2, tag_body)).unwrap();
    let bytes = swf.save(&lumen::SaveOptions { compression: lumen::Compression::None, encrypt: false }).unwrap();
    let swf = lumen::Swf::parse(&bytes).unwrap();
    let mut parsed = Vec::new();
    swf.walk(|_, t| {
        if let Some((d, _)) = lumen::abc::tag_abc(t) {
            parsed.push(Abc::parse(d).unwrap());
        }
    });
    let index = lumen::abc::decomp::index::AbcIndex::for_abcs(&parsed.iter().collect::<Vec<_>>());
    let e = lumen::abc::scripts::entries(&parsed[0]).into_iter().find(|e| e.full_name() == "Holder").expect("class entry");
    let source = lumen::abc::decomp::entry_source_with(&index, &parsed[0], &e, &lumen::abc::decomp::SwfContext::of(&swf), Cfg2::testing());
    // With three optionals on two parameters the corrected start (0) puts the first two
    // pool defaults on the parameters in order; the surplus third is dropped.
    assert!(source.contains("param1:* = 3"), "first default missing: {source}");
    assert!(source.contains("param2:* = 2"), "second default missing: {source}");
    assert!(!source.contains("= 1,"), "surplus default leaked: {source}");
}

fn roundtrip_method(abc: &mut Abc, return_type: usize, code: Vec<u8>) -> String {
    use lumen::abc::{asm::assemble_method, pcode::method_pcode, MethodBody, MethodInfo};

    abc.methods.push(MethodInfo {
        param_types: vec![], return_type, name: 0, flags: 0, optional: vec![], param_names: vec![],
    });
    abc.body_of.push(Some(0));
    abc.bodies.push(MethodBody {
        method: 0, max_stack: 1, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1,
        code: code.clone(), exceptions: vec![], traits: vec![],
    });
    let text = method_pcode(abc, 0);
    assemble_method(abc, 0, None, &text).unwrap();
    assert_eq!(abc.bodies[0].code, code);
    assert_eq!(abc.methods[0].return_type, return_type);
    text
}

#[test]
fn method_pcode_roundtrip_keeps_private_namespace_ordinals_exact() {
    use lumen::abc::{ns_kind, pool};

    let mut a = Abc::empty();
    pool::ns(&mut a, ns_kind::PRIVATE, "dup\u{e000}");
    let plain = pool::ns(&mut a, ns_kind::PRIVATE, "dup");
    let namespaces = a.constants.namespaces.clone();
    let text = roundtrip_method(&mut a, 0, vec![0x31, plain as u8, 0x48]);
    assert!(text.contains(r#"PrivateNamespace("dup")"#), "{text}");
    assert_eq!(a.constants.namespaces, namespaces);
}

#[test]
fn method_pcode_roundtrip_expands_deep_acyclic_type_names() {
    use lumen::abc::{ns_kind, pool, Multiname};

    for depth in [17, 18] {
        let mut a = Abc::empty();
        let vector = pool::qname_of(&mut a, "Vector", ns_kind::PACKAGE, "__AS3__.vec");
        let mut ty = pool::qname_of(&mut a, "int", ns_kind::PACKAGE, "");
        for _ in 0..depth {
            ty = pool::mn(&mut a, Multiname::TypeName { name: vector, params: vec![ty] });
        }
        let count = a.constants.multinames.len();
        let text = roundtrip_method(&mut a, ty, vec![0x20, 0x48]);
        assert_eq!(a.constants.multinames.len(), count);
        if depth == 17 {
            assert_eq!(text.matches("TypeName(").count(), depth);
        } else {
            assert!(text.contains(&format!("Unknown({ty})")), "{text}");
        }
    }
}

#[test]
fn method_pcode_roundtrip_keeps_duplicate_package_namespace_ordinals_exact() {
    use lumen::abc::{ns_kind, Namespace};

    let mut a = Abc::empty();
    a.constants.strings = vec![String::new(), "flash.display".into(), "flash.display".into()];
    a.constants.namespaces = vec![
        Namespace { kind: 0, name: 0 },
        Namespace { kind: ns_kind::PACKAGE, name: 1 },
        Namespace { kind: ns_kind::PACKAGE, name: 1 }, // same string index
        Namespace { kind: ns_kind::PACKAGE, name: 2 }, // distinct string index, same spelling
    ];
    let namespaces = a.constants.namespaces.clone();
    // pushnamespace 2; pop; pushnamespace 3; returnvalue
    let text = roundtrip_method(&mut a, 0, vec![0x31, 2, 0x29, 0x31, 3, 0x48]);
    assert!(text.contains(r#"PackageNamespace("flash.display","1")"#), "{text}");
    assert!(text.contains(r#"PackageNamespace("flash.display","2")"#), "{text}");
    assert_eq!(a.constants.namespaces, namespaces);
}

#[test]
fn method_pcode_roundtrip_preserves_unknown_string_indices_in_names() {
    use lumen::abc::{ns_kind, Multiname, Namespace};

    let mut a = Abc::empty();
    a.constants.strings = vec![String::new(), "ok".into()];
    a.constants.namespaces = vec![
        Namespace { kind: 0, name: 0 },
        Namespace { kind: ns_kind::PACKAGE, name: 99 },
        Namespace { kind: ns_kind::PRIVATE, name: 77 },
    ];
    a.constants.multinames = vec![
        Multiname::QName { attr: false, ns: 0, name: 0 },
        Multiname::QName { attr: false, ns: 1, name: 88 },
    ];
    let namespaces = a.constants.namespaces.clone();
    let multinames = a.constants.multinames.clone();
    // pushnamespace 2; pop; pushnull; returnvalue (with return_type = QName(PackageNamespace(Unknown(99)), Unknown(88)))
    let text = roundtrip_method(&mut a, 1, vec![0x31, 2, 0x29, 0x20, 0x48]);
    assert!(text.contains("PackageNamespace(Unknown(99))"), "{text}");
    assert!(text.contains("PrivateNamespace(Unknown(77))"), "{text}");
    assert!(text.contains("Unknown(88)"), "{text}");
    assert_eq!(a.constants.namespaces, namespaces);
    assert_eq!(a.constants.multinames, multinames);
}

#[test]
fn method_pcode_roundtrip_accepts_zero_arg_type_name() {
    use lumen::abc::{ns_kind, pool, Multiname};

    let mut a = Abc::empty();
    let vector = pool::qname_of(&mut a, "Vector", ns_kind::PACKAGE, "__AS3__.vec");
    let empty_ty = pool::mn(&mut a, Multiname::TypeName { name: vector, params: vec![] });
    let count = a.constants.multinames.len();
    let text = roundtrip_method(&mut a, empty_ty, vec![0x20, 0x48]);
    assert!(text.contains("<>"), "{text}");
    assert_eq!(a.constants.multinames.len(), count);
}

fn push_empty_method(abc: &mut Abc) -> usize {
    use lumen::abc::{MethodBody, MethodInfo};
    let mi = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    let bi = abc.bodies.len();
    abc.bodies.push(MethodBody { method: mi, max_stack: 2, max_regs: 2, init_scope_depth: 0, max_scope_depth: 2, code: vec![0xD0, 0x30, 0x47], exceptions: vec![], traits: vec![] });
    abc.body_of.push(Some(bi));
    mi
}

#[test]
fn callmethod_resolves_cross_abc_inherited_disp_id() {
    use lumen::abc::decomp::{ctx::Config as Cfg2, index::AbcIndex, SwfContext};
    use lumen::abc::{ns_kind, pool, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData};

    // ABC 0 defines Sub extends Base (added BEFORE ABC 1 to also verify order independence).
    let mut sub_abc = Abc::empty();
    let pkg = pool::ns(&mut sub_abc, ns_kind::PACKAGE, "demo");
    let base_mn = pool::qname(&mut sub_abc, pkg, "Base");
    let sub_mn = pool::qname(&mut sub_abc, pkg, "Sub");
    let run_mn = pool::qname(&mut sub_abc, pkg, "run");
    let sub_iinit = push_empty_method(&mut sub_abc);
    let sub_cinit = push_empty_method(&mut sub_abc);
    let sub_sinit = push_empty_method(&mut sub_abc);
    let run_mi = sub_abc.methods.len();
    sub_abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    let run_bi = sub_abc.bodies.len();
    // getlocal0; pushscope; getlocal0; callmethod disp_id=1, argc=0; pop; returnvoid
    sub_abc.bodies.push(MethodBody {
        method: run_mi,
        max_stack: 2,
        max_regs: 1,
        init_scope_depth: 0,
        max_scope_depth: 1,
        code: vec![0xD0, 0x30, 0xD0, 0x43, 0x01, 0x00, 0x29, 0x47],
        exceptions: vec![],
        traits: vec![],
    });
    sub_abc.body_of.push(Some(run_bi));
    sub_abc.instances.push(Instance {
        name: sub_mn,
        super_name: base_mn,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit: sub_iinit,
        traits: vec![Trait { name: run_mn, attrs: 0, data: TraitData::Method { disp_id: 2, method: run_mi }, metadata: vec![] }],
    });
    sub_abc.classes.push(Class { cinit: sub_cinit, traits: vec![] });
    sub_abc.scripts.push(Script {
        init: sub_sinit,
        traits: vec![Trait { name: sub_mn, attrs: 0, data: TraitData::Class { slot_id: 1, class: 0 }, metadata: vec![] }],
    });

    // ABC 1 defines Base with inherited method hello() at disp_id=1.
    let mut base_abc = Abc::empty();
    let bpkg = pool::ns(&mut base_abc, ns_kind::PACKAGE, "demo");
    let b_mn = pool::qname(&mut base_abc, bpkg, "Base");
    let hello_mn = pool::qname(&mut base_abc, bpkg, "hello");
    let b_iinit = push_empty_method(&mut base_abc);
    let b_cinit = push_empty_method(&mut base_abc);
    let b_sinit = push_empty_method(&mut base_abc);
    let hello_mi = push_empty_method(&mut base_abc);
    base_abc.instances.push(Instance {
        name: b_mn,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit: b_iinit,
        traits: vec![Trait { name: hello_mn, attrs: 0, data: TraitData::Method { disp_id: 1, method: hello_mi }, metadata: vec![] }],
    });
    base_abc.classes.push(Class { cinit: b_cinit, traits: vec![] });
    base_abc.scripts.push(Script {
        init: b_sinit,
        traits: vec![Trait { name: b_mn, attrs: 0, data: TraitData::Class { slot_id: 1, class: 0 }, metadata: vec![] }],
    });

    let index = AbcIndex::for_abcs(&[&sub_abc, &base_abc]);
    let entry = lumen::abc::scripts::entries(&sub_abc).into_iter().find(|e| e.full_name() == "demo.Sub").expect("Sub entry");
    let source = lumen::abc::decomp::entry_source_with(&index, &sub_abc, &entry, &SwfContext::default(), Cfg2::testing());
    assert!(source.contains("hello()"), "expected cross-ABC disp_id=1 to resolve to hello():\n{source}");
    assert!(!source.contains("disp#1"), "must not fall back to disp#1:\n{source}");
}

#[test]
fn callmethod_distinguishes_private_and_public_same_name_classes() {
    use lumen::abc::decomp::{ctx::Config as Cfg2, index::AbcIndex, SwfContext};
    use lumen::abc::{ns_kind, pool, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData};

    let mut abc = Abc::empty();
    let pub_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "");
    let priv_ns = pool::ns(&mut abc, ns_kind::PRIVATE, "Host.as$1");
    let pub_helper = pool::qname(&mut abc, pub_ns, "Helper");
    let priv_helper = pool::qname(&mut abc, priv_ns, "Helper");
    let pub_hit = pool::qname(&mut abc, pub_ns, "pubHit");
    let priv_hit = pool::qname(&mut abc, pub_ns, "privHit");
    let host_mn = pool::qname(&mut abc, pub_ns, "Host");
    let run_mn = pool::qname(&mut abc, pub_ns, "run");

    // Class 0: public Helper (disp_id 1 -> pubHit)
    let m0 = push_empty_method(&mut abc);
    let m1 = push_empty_method(&mut abc);
    let m2 = push_empty_method(&mut abc);
    abc.instances.push(Instance {
        name: pub_helper,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit: m0,
        traits: vec![Trait { name: pub_hit, attrs: 0, data: TraitData::Method { disp_id: 1, method: m2 }, metadata: vec![] }],
    });
    abc.classes.push(Class { cinit: m1, traits: vec![] });

    // Class 1: private Helper (disp_id 1 -> privHit)
    let m3 = push_empty_method(&mut abc);
    let m4 = push_empty_method(&mut abc);
    let m5 = push_empty_method(&mut abc);
    abc.instances.push(Instance {
        name: priv_helper,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit: m3,
        traits: vec![Trait { name: priv_hit, attrs: 0, data: TraitData::Method { disp_id: 1, method: m5 }, metadata: vec![] }],
    });
    abc.classes.push(Class { cinit: m4, traits: vec![] });

    // Class 2: Host.run(a:priv Helper, b:pub Helper) calls disp_id 1 on each.
    let m6 = push_empty_method(&mut abc);
    let m7 = push_empty_method(&mut abc);
    let run_mi = abc.methods.len();
    abc.methods.push(MethodInfo {
        param_types: vec![priv_helper, pub_helper],
        return_type: 0,
        name: 0,
        flags: 0,
        optional: vec![],
        param_names: vec![],
    });
    let run_bi = abc.bodies.len();
    // getlocal0; pushscope; getlocal1; callmethod 1, 0; pop; getlocal2; callmethod 1, 0; pop; returnvoid
    abc.bodies.push(MethodBody {
        method: run_mi,
        max_stack: 2,
        max_regs: 3,
        init_scope_depth: 0,
        max_scope_depth: 1,
        code: vec![0xD0, 0x30, 0xD1, 0x43, 0x01, 0x00, 0x29, 0xD2, 0x43, 0x01, 0x00, 0x29, 0x47],
        exceptions: vec![],
        traits: vec![],
    });
    abc.body_of.push(Some(run_bi));
    abc.instances.push(Instance {
        name: host_mn,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit: m6,
        traits: vec![Trait { name: run_mn, attrs: 0, data: TraitData::Method { disp_id: 1, method: run_mi }, metadata: vec![] }],
    });
    abc.classes.push(Class { cinit: m7, traits: vec![] });

    let sinit = push_empty_method(&mut abc);
    abc.scripts.push(Script {
        init: sinit,
        traits: vec![
            Trait { name: pub_helper, attrs: 0, data: TraitData::Class { slot_id: 1, class: 0 }, metadata: vec![] },
            Trait { name: priv_helper, attrs: 0, data: TraitData::Class { slot_id: 2, class: 1 }, metadata: vec![] },
            Trait { name: host_mn, attrs: 0, data: TraitData::Class { slot_id: 3, class: 2 }, metadata: vec![] },
        ],
    });

    let index = AbcIndex::for_abcs(&[&abc]);
    let entry = lumen::abc::scripts::entries(&abc).into_iter().find(|e| e.full_name() == "Host").expect("Host entry");
    let source = lumen::abc::decomp::entry_source_with(&index, &abc, &entry, &SwfContext::default(), Cfg2::testing());
    assert!(source.contains("param1.privHit()"), "private Helper param must resolve to privHit():\n{source}");
    assert!(source.contains("param2.pubHit()"), "public Helper param must resolve to pubHit():\n{source}");
}

#[test]
fn callmethod_distinguishes_static_and_instance_disp_id_tables() {
    use lumen::abc::decomp::{ctx::Config as Cfg2, index::AbcIndex, SwfContext};
    use lumen::abc::{ns_kind, pool, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData};

    let mut abc = Abc::empty();
    let pub_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
    let cls_mn = pool::qname(&mut abc, pub_ns, "Dual");
    let stat_hit = pool::qname(&mut abc, pub_ns, "statHit");
    let inst_hit = pool::qname(&mut abc, pub_ns, "instHit");
    let inst_only = pool::qname(&mut abc, pub_ns, "instOnly");
    let run_mn = pool::qname(&mut abc, pub_ns, "run");

    let iinit = push_empty_method(&mut abc);
    let cinit = push_empty_method(&mut abc);
    let m_stat = push_empty_method(&mut abc);
    let m_inst = push_empty_method(&mut abc);
    let m_inst_only = push_empty_method(&mut abc);

    let run_mi = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    let run_bi = abc.bodies.len();
    // getlocal0; pushscope;
    // getlex Dual; callmethod 1, 0; pop;       -> Dual.statHit()
    // getlex Dual; callmethod 2, 0; pop;       -> Dual.disp#2() (must NOT fall back to instOnly)
    // getlocal0; callmethod 1, 0; pop;         -> this.instHit()
    // returnvoid
    abc.bodies.push(MethodBody {
        method: run_mi,
        max_stack: 2,
        max_regs: 1,
        init_scope_depth: 0,
        max_scope_depth: 1,
        code: vec![
            0xD0, 0x30,
            0x60, cls_mn as u8, 0x43, 0x01, 0x00, 0x29,
            0x60, cls_mn as u8, 0x43, 0x02, 0x00, 0x29,
            0xD0, 0x43, 0x01, 0x00, 0x29,
            0x47,
        ],
        exceptions: vec![],
        traits: vec![],
    });
    abc.body_of.push(Some(run_bi));

    abc.instances.push(Instance {
        name: cls_mn,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![
            Trait { name: inst_hit, attrs: 0, data: TraitData::Method { disp_id: 1, method: m_inst }, metadata: vec![] },
            Trait { name: inst_only, attrs: 0, data: TraitData::Method { disp_id: 2, method: m_inst_only }, metadata: vec![] },
            Trait { name: run_mn, attrs: 0, data: TraitData::Method { disp_id: 3, method: run_mi }, metadata: vec![] },
        ],
    });
    abc.classes.push(Class {
        cinit,
        traits: vec![
            Trait { name: stat_hit, attrs: 0, data: TraitData::Method { disp_id: 1, method: m_stat }, metadata: vec![] },
        ],
    });
    let sinit = push_empty_method(&mut abc);
    abc.scripts.push(Script {
        init: sinit,
        traits: vec![Trait { name: cls_mn, attrs: 0, data: TraitData::Class { slot_id: 1, class: 0 }, metadata: vec![] }],
    });

    let index = AbcIndex::for_abcs(&[&abc]);
    let entry = lumen::abc::scripts::entries(&abc).into_iter().find(|e| e.full_name() == "demo.Dual").expect("Dual entry");
    let source = lumen::abc::decomp::entry_source_with(&index, &abc, &entry, &SwfContext::default(), Cfg2::testing());
    assert!(source.contains("Dual.statHit()"), "static getlex disp_id=1 must resolve to statHit():\n{source}");
    assert!(source.contains("Dual.disp#2()"), "static getlex disp_id=2 must NOT leak instance trait instOnly():\n{source}");
    assert!(source.contains("this.instHit()") || source.contains("instHit()"), "instance receiver disp_id=1 must resolve to instHit():\n{source}");
}
