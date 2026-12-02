//! Walkthrough of the AST-inspection and selective-export APIs.
//!
//! Builds one small SWF in memory and shows, using only the crate's public API:
//! 1. `visit_script_asts` — the borrowed AST (`ScriptAst`) read synchronously into an owned
//!    summary, plus the owned `AstVisit` values and per-path decompilation errors.
//! 2. `as3_pack_sources` — the owned (path, source) results, the mainline the visited paths
//!    must reproduce.
//! 3. `write_scripts_filtered` — selective export with a path filter; a panicking pack or a
//!    file error is returned alongside the written file count, while a failed method
//!    conversion prints an error comment inside the file instead.
//!
//! `cargo run -p lumen --example api_walkthrough` prints the summaries and writes the export
//! into a dedicated temp directory.

use std::collections::BTreeMap;

use lumen::abc::ns_kind::PACKAGE;
use lumen::abc::pool::{ns, qname, str_id};
use lumen::abc::{Abc, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData};
use lumen::export::{Exporter, ScriptAst};
use lumen::tags::{code, Tag};
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf};

fn main() {
    let swf = fixture_swf();

    // 1. Borrowed ASTs: the visitor sees the pack's converted bodies (`PackAst`) while they are
    //    alive, and returns an owned summary per script path.
    let (visits, errors) = Exporter::new(&swf).visit_script_asts(|path, ast| match ast {
        ScriptAst::As3 { ast, .. } => Summary {
            path: path.to_string(),
            kind: "as3",
            bodies: ast.methods().count(),
            failed: ast.methods().filter(|(_, r)| r.is_err()).count(),
            closures: ast.closures().iter().map(|c| (c.method, c.result.is_err())).collect(),
            moved: ast.declaration_initializers().map(|d| (d.name.raw(), d.method)).collect(),
        },
        ScriptAst::As2(items) => Summary { path: path.to_string(), kind: "as2", bodies: items.len(), failed: 0, closures: vec![], moved: vec![] },
    });
    assert!(visits.iter().any(|v| v.value.kind == "as3"), "the fixture produced no AS3 visit");
    assert!(errors.is_empty(), "the fixture must decompile cleanly: {errors:?}");
    assert!(visits.iter().all(|v| v.value.failed == 0), "no conversion may fail in the fixture");
    assert!(visits.iter().any(|v| !v.value.closures.is_empty()), "the fixture reports a closure");
    assert!(visits.iter().any(|v| !v.value.moved.is_empty()), "the fixture reports a moved initializer");
    println!("== visited ASTs ==");
    for v in &visits {
        let s = &v.value;
        println!("{} [{}] bodies={} failed={} closures={:?} moved={:?}", s.path, s.kind, s.bodies, s.failed, s.closures, s.moved);
    }
    for e in &errors {
        println!("error: {e}");
    }

    // 2. Owned results: the serial export is the mainline; every visited AS3 path must be on it.
    let (serial, _) = Exporter::new(&swf).as3_pack_sources(false, false);
    let serial: BTreeMap<String, String> = serial.into_iter().collect();
    println!("\n== paths follow the serial order ==");
    for v in &visits {
        if v.value.kind == "as3" {
            let on_serial = serial.contains_key(&v.path);
            println!("{}: on the serial path list = {on_serial}", v.path);
            assert!(on_serial, "a visited path left the serial order");
        }
    }

    // 3. Selective export: the filter sees each final `.as` path once, in serial order. The
    //    output directory is run-unique, so concurrent runs never touch each other's files.
    let out = std::env::temp_dir().join(format!("lumen-api-walkthrough-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    let (files, errors) = Exporter::new(&swf).write_scripts_filtered(&out, |p| p.ends_with("Greeting.as"));
    println!("\n== selective export ==");
    println!("wrote {files} files, filter/write errors: {errors:?}");
    assert_eq!(files, 1, "the filter selects exactly one pack");
    assert!(errors.is_empty(), "the selected pack must write cleanly: {errors:?}");
    let written = std::fs::read_to_string(out.join("scripts").join("Greeting.as")).expect("the selected pack was written");
    assert_eq!(written, serial["Greeting.as"], "the selective output matches the serial mainline");
    for (path, source) in &serial {
        println!("--- {path} ---\n{source}");
    }
    let _ = std::fs::remove_dir_all(out);
}

/// Owned per-script summary produced by the visitor.
#[derive(Debug)]
struct Summary {
    path: String,
    kind: &'static str,
    /// Converted method bodies for AS3, top-level statements for AS2.
    bodies: usize,
    failed: usize,
    /// `(closure method, conversion failed)` in reporting order.
    closures: Vec<(usize, bool)>,
    /// Moved declaration initializers: `(qualified name, producing initializer method)`.
    moved: Vec<(String, usize)>,
}

/// One SWF with one ABC: a class `Greeting` plus the package slot `message`, whose script
/// initializer assigns the slot a closure, so the declaration initializer moves out of the
/// initializer's converted body.
fn fixture_swf() -> Swf {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let pkg = ns(&mut abc, PACKAGE, "");
    let class_name = qname(&mut abc, pkg, "Greeting");
    let slot_name = qname(&mut abc, pkg, "message");
    let hi = str_id(&mut abc, "hi");
    assert!(hi < 128, "the fixture keeps operand encodings single-byte");

    // Method 0: the script initializer, `message = function() { return "hi"; }`.
    let init = add_method(&mut abc);
    set_body(&mut abc, init, vec![0xD0, 0x30, 0x64, 0x40, 0x01, 0x6D, 0x01, 0x47]); // getlocal0; pushscope; getglobalscope; newfunction 1; setslot 1; returnvoid
    // Method 1: the closure body, `return "hi";`.
    let closure = add_method(&mut abc);
    set_body(&mut abc, closure, vec![0xD0, 0x30, 0x2C, hi as u8, 0x48]); // getlocal0; pushscope; pushstring "hi"; returnvalue
    // Methods 2/3: the class iinit/cinit.
    let iinit = add_method(&mut abc);
    set_body(&mut abc, iinit, vec![0xD0, 0x30, 0x47]); // getlocal0; pushscope; returnvoid
    let cinit = add_method(&mut abc);
    set_body(&mut abc, cinit, vec![0xD0, 0x30, 0x47]);

    let class = abc.instances.len();
    abc.instances.push(Instance { name: class_name, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] });
    abc.classes.push(Class { cinit, traits: vec![] });

    abc.scripts.push(Script {
        init,
        traits: vec![
            Trait { name: slot_name, attrs: 0, data: TraitData::Slot { slot_id: 1, type_name: 0, value: None }, metadata: vec![] },
            Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 2, class }, metadata: vec![] },
        ],
    });

    let mut swf = Swf::new(10, Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 }, 24.0, 1, vec![Tag::new(code::SHOW_FRAME, vec![]), Tag::new(code::END, vec![])]);
    let mut tag_body = Vec::new();
    tag_body.extend_from_slice(&0u32.to_le_bytes());
    tag_body.extend_from_slice(b"example");
    tag_body.push(0);
    tag_body.extend_from_slice(&abc.to_bytes());
    let at = swf.timeline.tags.iter().position(|t| t.code == code::END).expect("fixture has an End tag");
    swf.insert_tag(&[at], Tag::new(code::DO_ABC2, tag_body)).expect("fixture tag insertion succeeds");

    let data = swf.save(&SaveOptions { compression: Compression::None, encrypt: false }).unwrap();
    Swf::parse(&data).expect("the fixture SWF parses")
}

fn add_method(abc: &mut Abc) -> usize {
    let m = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    m
}

fn set_body(abc: &mut Abc, method: usize, code: Vec<u8>) {
    abc.bodies.push(MethodBody { method, max_stack: 2, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code, exceptions: vec![], traits: vec![] });
}
