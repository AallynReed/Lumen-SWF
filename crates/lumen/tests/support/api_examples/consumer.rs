//! The two-SWF diff consumer shared verbatim by the `diff_two_swfs` example and its
//! acceptance tests: raw-ABC identity, discovery catalog, selection, AST snapshot evidence,
//! and the verdict function. The example adds only the CLI/demo layer; the tests assert
//! against this exact implementation.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use lumen::abc::ns_kind;
use lumen::abc::{Abc, Multiname, Trait, TraitData};
use lumen::abc::decomp::inspection::{BodyState, ClosureState, Owner};
use lumen::abc::decomp::item::{K, List};
use lumen::abc::decomp::script::PackAst;
use lumen::export::inspection::{
    Coverage, DiagnosticKind, DiagnosticPhase, InputReport, InputView, PackId, PackStatus,
    PackView, Selection, Stage,
};
use lumen::export::Exporter;
use lumen::Swf;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct QName {
    pub namespace_kind: u8,
    pub namespace: String,
    pub local: String,
    pub attribute: bool,
}

/// Only package-namespace names count as identity. A zero multiname name (the "*" index) has
/// no string to resolve, and private or internal namespaces need owner context this consumer
/// does not track, so such declarations are left out rather than guessed at.
pub fn raw_name(abc: &Abc, index: usize) -> Option<QName> {
    let Multiname::QName { attr, ns, name } = abc.constants.multinames.get(index)? else {
        return None;
    };
    if *name == 0 {
        return None;
    }
    let namespace = abc.constants.namespaces.get(*ns)?;
    if namespace.kind != ns_kind::PACKAGE {
        return None;
    }
    Some(QName {
        namespace_kind: namespace.kind,
        namespace: abc.constants.strings.get(namespace.name)?.clone(),
        local: abc.constants.strings.get(*name)?.clone(),
        attribute: *attr,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Symbol {
    pub class: QName,
    pub is_static: bool,
    pub member: QName,
    pub trait_kind: u8,
    /// `final`/`override` bits of the declaring trait: a visibility or dispatch change is a
    /// modification even when the signature and body are identical.
    pub attrs: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Coordinate {
    pub abc: u32,
    pub script: usize,
    pub pack: usize,
}

impl From<PackId> for Coordinate {
    fn from(id: PackId) -> Self {
        Self { abc: id.abc_ordinal(), script: id.script(), pack: id.pack() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    pub parameters: Vec<Option<QName>>,
    pub returns: Option<QName>,
    pub flags: u8,
    pub defaults: Vec<String>,
}

fn signature(abc: &Abc, method: usize) -> Option<Signature> {
    let method = abc.methods.get(method)?;
    let resolve = |index| {
        if index == 0 {
            Some(None)
        } else {
            raw_name(abc, index).map(Some)
        }
    };
    Some(Signature {
        parameters: method
            .param_types
            .iter()
            .map(|&index| resolve(index))
            .collect::<Option<_>>()?,
        returns: resolve(method.return_type)?,
        flags: method.flags,
        defaults: method
            .optional
            .iter()
            .map(|value| {
                // All fixture defaults are UTF-8 constants. Other encodings are unresolved here.
                if value.kind == 1 {
                    abc.constants.strings.get(value.index).cloned()
                } else {
                    None
                }
            })
            .collect::<Option<_>>()?,
    })
}

pub type Attributes = Vec<(String, Vec<(String, String)>)>;

fn metadata(abc: &Abc, member: &Trait) -> Option<Attributes> {
    member
        .metadata
        .iter()
        .map(|&index| {
            let item = abc.metadata.get(index)?;
            if item.keys.len() != item.values.len() {
                return None;
            }
            let value = |i| abc.constants.strings.get(i).cloned();
            Some((
                value(item.name)?,
                item.keys
                    .iter()
                    .zip(&item.values)
                    .map(|(&key, &val)| Some((value(key)?, value(val)?)))
                    .collect::<Option<_>>()?,
            ))
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declaration {
    pub pack: Coordinate,
    pub tag: Vec<usize>,
    pub class_index: usize,
    pub member_index: usize,
    pub method: usize,
    pub signature: Option<Signature>,
    pub metadata: Option<Attributes>,
}

/// One side's full declaration inventory. `supported` is false as soon as the catalog skips
/// any relevant class or member declaration, so Added/Deleted can fail closed instead of
/// reporting a deletion that is really an unsupported declaration.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Catalog {
    pub declarations: BTreeMap<Symbol, Vec<Declaration>>,
    /// False as soon as any relevant declaration had to be skipped. `Default` starts `false`
    /// (fail closed for a hand-built catalog); `harvest` explicitly sets `true` first and
    /// only ever clears it.
    pub supported: bool,
}

/// Relevant declarations (the class traits this consumer keys its identity on, and the
/// members this consumer would catalogue under them) that the catalog had to skip: a class
/// trait pointing at a missing instance or an unresolvable class name, or a method member of
/// a supported class whose name this consumer cannot resolve. Out-of-scope declarations (a
/// non-class script trait, a non-method member) are not skips: they were never part of the
/// identity space, so their absence cannot hide a diff.
fn class_skips(pack: &PackView<'_>) -> bool {
    let abc = pack.abc();
    let mut unsupported = false;
    // A method member this consumer would have catalogued had its name resolved; a non-method
    // member is out of scope either way.
    let member_skip = |member: &Trait| member.method().is_some() && raw_name(abc, member.name).is_none();
    for &index in &pack.pack().traits {
        let TraitData::Class { class, .. } = pack.script_info().traits[index].data else {
            // A non-class script trait is not part of this consumer's identity space.
            continue;
        };
        let Some(instance) = abc.instances.get(class) else {
            unsupported = true;
            continue;
        };
        let Some(class_record) = abc.classes.get(class) else {
            unsupported = true;
            continue;
        };
        if raw_name(abc, instance.name).is_none() {
            unsupported = true;
        }
        if instance.traits.iter().any(&member_skip) || class_record.traits.iter().any(&member_skip) {
            unsupported = true;
        }
    }
    unsupported
}

pub fn declarations(pack: &PackView<'_>) -> impl Iterator<Item = (Symbol, Declaration)> {
    let abc = pack.abc();
    let mut entries = Vec::new();
    for &script_trait in &pack.pack().traits {
        let TraitData::Class { class, .. } = pack.script_info().traits[script_trait].data else {
            continue;
        };
        let (Some(instance), Some(class_record)) = (abc.instances.get(class), abc.classes.get(class)) else {
            continue;
        };
        let Some(class_name) = raw_name(abc, instance.name) else {
            continue;
        };
        for (is_static, traits) in [(false, &instance.traits), (true, &class_record.traits)] {
            for (member_index, member) in traits.iter().enumerate() {
                let (Some(method), Some(member_name)) =
                    (member.method(), raw_name(abc, member.name))
                else {
                    continue;
                };
                entries.push((
                    Symbol {
                        class: class_name.clone(),
                        is_static,
                        member: member_name,
                        trait_kind: member.kind(),
                        attrs: member.attrs,
                    },
                    Declaration {
                        pack: pack.id().into(),
                        tag: pack.abc_id().tag_path.clone(),
                        class_index: class,
                        member_index,
                        method,
                        signature: signature(abc, method),
                        metadata: metadata(abc, member),
                    },
                ));
            }
        }
    }
    entries.into_iter()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shape {
    ReturnString(String),
    ReturnClosure { value: String, signature: Signature },
}

/// The AST evidence the consumer compares: the body's value shape, the raw literal-pool index
/// the printed string came from (exact ABC evidence), and the closure occurrence's print
/// linkage. `shape: None` means the body's AST did not resolve to a supported shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Body {
    pub shape: Option<Shape>,
    pub literal_pool_index: Option<usize>,
    pub closure_evidence: Option<(usize, usize, Option<usize>)>,
}

fn string_return(items: &List) -> Option<String> {
    let items = items.borrow();
    let [item] = items.as_slice() else { return None };
    let item = item.borrow();
    if !matches!(item.k, K::ReturnValue) {
        return None;
    }
    let operand = item.value.as_ref()?.borrow();
    if let K::Str(value) = &operand.k {
        Some(value.clone())
    } else {
        None
    }
}

/// The inspect callback: reads each selected pack's AST into per-symbol evidence, matching
/// the decompiler's own `Owner::Trait` records against the catalogued declarations.
pub fn snapshot(pack: PackView<'_>, ast: PackAst<'_>) -> Vec<(Symbol, Body)> {
    declarations(&pack)
        .map(|(symbol, d)| {
            let mut value = Body { shape: None, literal_pool_index: None, closure_evidence: None };
            let mut bodies = ast.body_states().filter(|(body, _)| {
                body.method == d.method
                    && matches!(&body.owner, Owner::Trait(owner) if owner.class == d.class_index as i32
                        && owner.script == d.pack.script && owner.ordinal == d.member_index && owner.is_static == symbol.is_static)
            });
            if let Some(((root, BodyState::Ok), None)) =
                bodies.next().map(|first| (first, bodies.next()))
            {
                if let Some(converted) = root.ok() {
                    if let Some(text) = string_return(&converted.items) {
                        // Fixture-specific operand reader for getlocal0, pushscope,
                        // pushstring u8, returnvalue. Retain the original index for the
                        // assertion and check its resolved string independently.
                        if let Some([0xd0, 0x30, 0x2c, index, 0x48]) =
                            pack.abc().body(d.method).map(|body| body.code.as_slice())
                        {
                            assert_eq!(
                                pack.abc().constants.string(*index as usize),
                                Some(text.as_str())
                            );
                            value.literal_pool_index = Some(*index as usize);
                            value.shape = Some(Shape::ReturnString(text));
                        }
                    } else {
                        let items = converted.items.borrow();
                        if let [statement] = items.as_slice() {
                            let statement = statement.borrow();
                            if let Some(node) = statement
                                .value
                                .as_ref()
                                .filter(|_| matches!(statement.k, K::ReturnValue))
                            {
                                let mut occurrences = ast.closure_states().filter(|(c, _)| {
                                    c.root_occurrence == Some(root.id)
                                        && c.parent.is_none()
                                        && c.node.as_ref().is_some_and(|origin| Rc::ptr_eq(origin, node))
                                });
                                if let Some(((closure, ClosureState::Ok), None)) =
                                    occurrences.next().map(|first| (first, occurrences.next()))
                                {
                                    if let K::NewFunction { method, .. } = node.borrow().k {
                                        assert_eq!(closure.method, method);
                                        value.shape = closure
                                            .result
                                            .as_ref()
                                            .ok()
                                            .and_then(|body| string_return(&body.items))
                                            .and_then(|value| {
                                                signature(pack.abc(), closure.method)
                                                    .map(|signature| Shape::ReturnClosure { value, signature })
                                            });
                                        value.closure_evidence =
                                            Some((root.id, closure.id, node.borrow().src));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            (symbol, value)
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub struct PackEvidence {
    pub coordinate: Coordinate,
    pub path: Option<String>,
    pub status: PackStatus,
    pub coverage: Coverage,
    pub bodies: Vec<(Symbol, Body)>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Evidence {
    pub inventory: Coverage,
    pub ast: Coverage,
    pub packs: Vec<PackEvidence>,
    // Location text here retains original tag/pack coordinates. Normalize only the input ID.
    pub diagnostics: Vec<(DiagnosticKind, DiagnosticPhase, Stage, String, String)>,
}

pub fn owned_report(report: InputReport<Vec<(Symbol, Body)>>) -> Evidence {
    let input = format!("InputId({})", report.identity.id.0);
    Evidence {
        inventory: report.inventory_coverage,
        ast: report.ast_coverage,
        packs: report
            .packs
            .into_iter()
            .map(|pack| {
                assert_eq!(
                    pack.status == PackStatus::Done,
                    pack.value.is_some(),
                    "Done tracks callback completion"
                );
                PackEvidence {
                    coordinate: pack.id.into(),
                    path: pack.path,
                    status: pack.status,
                    coverage: pack.ast_coverage,
                    bodies: pack.value.unwrap_or_default(),
                }
            })
            .collect(),
        diagnostics: report
            .diagnostics
            .into_iter()
            .map(|d| {
                (
                    d.kind,
                    d.phase,
                    d.stage,
                    format!("{:?}", d.location).replacen(&input, "InputId(_)", 1),
                    d.message,
                )
            })
            .collect(),
    }
}

pub fn paired_packs(left: &Catalog, right: &Catalog) -> [BTreeSet<Coordinate>; 2] {
    let mut selected = [BTreeSet::new(), BTreeSet::new()];
    for (symbol, candidates) in &left.declarations {
        if let ([a], Some([b])) =
            (candidates.as_slice(), right.declarations.get(symbol).map(Vec::as_slice))
        {
            selected[0].insert(a.pack.clone());
            selected[1].insert(b.pack.clone());
        }
    }
    selected
}

pub fn harvest(view: &InputView<'_>) -> Catalog {
    let mut catalog = Catalog::default();
    catalog.supported = true;
    // ABCs whose constant pool holds lossy strings: their printed names cannot be trusted as
    // cross-version identity (a lossy byte may decode to the same text on both sides while
    // the originals differ), so the conservative consumer skips their declarations and marks
    // the side unsupported. The inventory stays Complete — this is identity uncertainty, not
    // structural damage.
    let lossy_abc_ordinals: std::collections::HashSet<u32> = view
        .abcs()
        .filter(|a| !a.notes().lossy_strings.is_empty())
        .map(|a| a.id().ordinal)
        .collect();
    for pack in view.packs() {
        if lossy_abc_ordinals.contains(&pack.id().abc_ordinal()) {
            catalog.supported = false;
            continue;
        }
        if class_skips(&pack) {
            catalog.supported = false;
        }
        for (symbol, declaration) in declarations(&pack) {
            catalog
                .declarations
                .entry(symbol)
                .or_default()
                .push(declaration);
        }
    }
    catalog
}

pub fn select(view: &InputView<'_>, coordinates: &BTreeSet<Coordinate>) -> Selection {
    Selection::only(
        view.packs()
            .map(|p| p.id())
            .filter(|&id| coordinates.contains(&id.into())),
    )
}

pub fn never_inspect(_: PackView<'_>, _: PackAst<'_>) -> Vec<(Symbol, Body)> {
    panic!("discovery must not convert")
}

/// Discovery on both sides, then a second inspection of only the packs holding symbols the
/// two sides share. Each side is loaded once; the reports become owned evidence.
pub fn diff_swfs(swfs: &[Swf; 2]) -> ([Catalog; 2], [Evidence; 2]) {
    let catalogs = swfs.each_ref().map(|swf| {
        let catalog = std::sync::Mutex::new(None);
        Exporter::new(swf).inspect_as3(
            |view| {
                *catalog.lock().unwrap() = Some(harvest(view));
                Selection::None
            },
            never_inspect,
        );
        catalog.into_inner().unwrap().unwrap()
    });
    let selected = paired_packs(&catalogs[0], &catalogs[1]);
    let reports = [0, 1].map(|side| {
        Exporter::new(&swfs[side]).inspect_as3(|view| select(view, &selected[side]), snapshot)
    });
    (catalogs, reports.map(owned_report))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Same,
    Modified {
        signature: bool,
        metadata: bool,
        body: bool,
    },
    Added,
    Deleted,
    Unknown,
    Ambiguous,
    Partial,
}

pub fn compare(symbol: &Symbol, catalogs: &[Catalog; 2], evidence: &[Evidence; 2]) -> Verdict {
    let [left, right] = catalogs
        .each_ref()
        .map(|catalog| catalog.declarations.get(symbol).map_or(&[][..], Vec::as_slice));
    match (left, right) {
        ([a], [b]) => {
            let [old, new] = std::array::from_fn(|side| {
                let declaration = [a, b][side];
                evidence[side]
                    .packs
                    .iter()
                    .find(|pack| pack.coordinate == declaration.pack)?
                    .bodies
                    .iter()
                    .find(|(key, _)| key == symbol)?
                    .1
                    .shape
                    .as_ref()
            });
            if a.signature.is_none()
                || b.signature.is_none()
                || a.metadata.is_none()
                || b.metadata.is_none()
                || old.is_none()
                || new.is_none()
            {
                return Verdict::Partial;
            }
            let (signature, metadata, body) = (
                a.signature != b.signature,
                a.metadata != b.metadata,
                old != new,
            );
            if signature || metadata || body {
                Verdict::Modified {
                    signature,
                    metadata,
                    body,
                }
            } else {
                Verdict::Same
            }
        }
        ([.., _, _], _) | (_, [.., _, _]) => Verdict::Ambiguous,
        // A symbol present on one side only is a real addition/deletion only when both
        // inventories are complete AND both catalogs supported every relevant declaration:
        // the missing side may have skipped the symbol's declaration entirely, so trusting
        // only the present side would report a deletion that is really an unsupported
        // declaration there. Both flags together fail closed.
        ([_], [])
            if evidence.iter().all(|side| side.inventory == Coverage::Complete)
                && catalogs.iter().all(|c| c.supported) =>
        {
            Verdict::Deleted
        }
        ([], [_])
            if evidence.iter().all(|side| side.inventory == Coverage::Complete)
                && catalogs.iter().all(|c| c.supported) =>
        {
            Verdict::Added
        }
        ([_], []) | ([], [_]) => Verdict::Unknown,
        _ => Verdict::Unknown,
    }
}

/// Looks up a catalogued symbol by namespace/class/member path.
pub fn find_symbol<'a>(
    catalog: &'a Catalog,
    namespace: &str,
    class: &str,
    member: &str,
) -> Option<&'a Symbol> {
    catalog.declarations.keys().find(|s| {
        s.class.namespace == namespace && s.class.local == class && s.member.local == member
    })
}
