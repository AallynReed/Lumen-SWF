use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

use rayon::prelude::*;

use crate::abc::decomp::inspection::{Owner, TraitOwner};
use crate::diff::names::NameCache;
use crate::abc::{self, ns_kind, Abc, Trait, TraitData};
use crate::export::inspection::{InputId, InputView, PackId};
use crate::Swf;

pub(in crate::diff) use super::as2::{as2_index, As2Entry, As2Key};
use super::as3_format::*;
pub(in crate::diff) use super::as3_format::{
    activation_traits, as3_pcode_both, encode_graph, method_graph, MethodGraph,
};
use super::frame_scan::*;
use crate::diff::align::{self, Pair, ScriptFingerprint};
use crate::diff::frame_events::{FrameClassEvents, FrameEvents};
use crate::diff::pcode_norm::{
    as3_body_fingerprint, effective_slots, method_signature, name, render_body, AbcFastPools,
    CanonEncoder, MethodIds,
};
use crate::diff::util::matches_filter;
use crate::diff::{DiffOptions, DiffReport, ScriptMode};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::diff) struct PackKey {
    package: String,
    name: String,
    pub kind: Option<u8>,
    tag: Option<String>,
    duplicate: usize,
}

impl PackKey {
    pub fn display(&self) -> String {
        let mut name = if self.package.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.package, self.name)
        };
        if let Some(tag) = &self.tag {
            name.push_str(&format!(" [{tag}]"));
        }
        if self.duplicate > 0 {
            name.push_str(&format!(" #{}", self.duplicate + 1));
        }
        name
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::diff) enum UnitKey {
    ScriptInit,
    ClassInit(String),
    InstanceInit(String),
    Trait {
        class: String,
        is_static: bool,
        kind: u8,
        name: String,
        duplicate: usize,
    },
}

pub(in crate::diff) struct MethodEntry {
    pub owner: Owner,
    pub index: usize,
    pub name: String,
    /// `name` with the trait's namespace in front of the local name.
    pub qualified: String,
    pub signature: String,
    pub metadata: String,
    /// The comparison form: equal exactly when only compiler position values moved.
    pub drift_key: String,
    pub has_body: bool,
}

pub(in crate::diff) struct PackEntry {
    pub deobfuscate: bool,
    pub id: PackId,
    pub unique_idx: usize,
    pub structure: BTreeMap<String, String>,
    /// The semantic half of every `"{field} metadata"` structure entry: the same
    /// rendering with compiler position markers dropped.
    pub structure_drift_key: BTreeMap<String, String>,
    pub units: BTreeMap<UnitKey, MethodEntry>,
    pub frame_events: FrameEvents,
    /// Structure keys of this pack's instance `slot`/`const` traits. Their automatic slot
    /// ids follow the declaration order, so a renumbering there is layout noise rather
    /// than a semantic change.
    pub instance_slot_keys: BTreeSet<String>,
}

pub(in crate::diff) struct PackStub {
    pub id: PackId,
    pub abc_ordinal: u32,
    pub unique_idx: usize,
    pub script: usize,
    pub pack_idx: usize,
    pub traits: Vec<usize>,
    pub is_simple: bool,
}

pub(in crate::diff) struct UniqueAbcState {
    deobfuscate: bool,
    pub abc: Arc<Abc>,
    pools: OnceLock<AbcFastPools>,
    claimed_traits: OnceLock<Vec<Vec<bool>>>,
}

impl UniqueAbcState {
    fn new(abc: Arc<Abc>) -> Self {
        Self {
            abc,
            pools: OnceLock::new(),
            deobfuscate: false,
            claimed_traits: OnceLock::new(),
        }
    }

    pub fn pools(&self) -> &AbcFastPools {
        self.pools.get_or_init(|| AbcFastPools::new(&self.abc))
    }

    fn claimed(&self, inv_packs_in_abc: &[&crate::abc::decomp::script::Pack]) -> &[Vec<bool>] {
        self.claimed_traits.get_or_init(|| {
            let mut claimed: Vec<Vec<bool>> = self
                .abc
                .scripts
                .iter()
                .map(|s| vec![false; s.traits.len()])
                .collect();
            for p in inv_packs_in_abc {
                if let Some(script_claimed) = claimed.get_mut(p.script) {
                    for &t in &p.traits {
                        if let Some(slot) = script_claimed.get_mut(t) {
                            *slot = true;
                        }
                    }
                }
            }
            claimed
        })
    }
}

pub(in crate::diff) struct As3PairIndex<'a> {
    pub old_inventory: InputView<'a>,
    pub new_inventory: InputView<'a>,
    pub old_untraversable_sprites: Vec<(Vec<usize>, [u8; 32])>,
    pub new_untraversable_sprites: Vec<(Vec<usize>, [u8; 32])>,
    pub unique: Vec<Option<UniqueAbcState>>,
    pub old_packs: BTreeMap<PackKey, PackEntry>,
    pub new_packs: BTreeMap<PackKey, PackEntry>,
}

pub(in crate::diff) enum AlignedAs3 {
    SamePair(PackKey),
    Renamed(PackKey, PackKey, u16),
    Added(PackKey),
    Removed(PackKey),
}

impl<'a> As3PairIndex<'a> {
    pub fn build_and_align(
        old: &'a Swf,
        new: &'a Swf,
        opts: &DiffOptions,
        parallel: bool,
    ) -> (Self, Vec<AlignedAs3>) {
        let super::pair_inventory::PairInventory {
            old: old_inventory,
            new: new_inventory,
            dedup,
            old_untraversable_sprites,
            new_untraversable_sprites,
        } = super::pair_inventory::collect_pair(InputId(0), old, InputId(1), new, parallel);

        let mut unique: Vec<Option<UniqueAbcState>> = dedup
            .unique_abcs
            .into_iter()
            .map(|opt| opt.map(UniqueAbcState::new))
            .collect();

        if opts.deobfuscate && dedup.old_unique_of_ordinal != dedup.new_unique_of_ordinal {
            // A shared unique ABC must use the same evidence as both sides' AST inspection:
            // one untrustworthy occurrence must not rewrite the other's p-code representation.
            let mut trustworthy_unique = vec![true; unique.len()];
            for (views, unique_map) in [
                (old_inventory.abcs(), &dedup.old_unique_of_ordinal),
                (new_inventory.abcs(), &dedup.new_unique_of_ordinal),
            ] {
                for (view, uid_opt) in views.zip(unique_map) {
                    if let Some(uid) = *uid_opt {
                        if !view.absence_trustworthy() {
                            trustworthy_unique[uid] = false;
                        }
                    }
                }
            }
            let deobf_one = |(uid, state_opt): (usize, &mut Option<UniqueAbcState>)| {
                if !trustworthy_unique[uid] {
                    return;
                }
                if let Some(state) = state_opt {
                    let mut abc = (*state.abc).clone();
                    deobfuscate_reachable_methods(&mut abc);
                    *state = UniqueAbcState::new(Arc::new(abc));
                    state.deobfuscate = true;
                }
            };
            if parallel && unique.len() > 1 {
                unique.par_iter_mut().enumerate().for_each(deobf_one);
            } else {
                unique.iter_mut().enumerate().for_each(deobf_one);
            }
        }

        struct RawStub {
            id: PackId,
            abc_ordinal: u32,
            unique_idx: usize,
            script: usize,
            pack_idx: usize,
            traits: Vec<usize>,
            is_simple: bool,
            package: String,
            name: String,
            kind: Option<u8>,
            abc_name: Option<String>,
        }

        let old_abc_names: Vec<Option<String>> = old_inventory
            .abcs()
            .map(|v| v.name().filter(|n| !n.is_empty()).map(str::to_owned))
            .collect();
        let new_abc_names: Vec<Option<String>> = new_inventory
            .abcs()
            .map(|v| v.name().filter(|n| !n.is_empty()).map(str::to_owned))
            .collect();

        let collect_raw_stubs = |inv: &InputView<'_>,
                                 unique_map: &[Option<usize>],
                                 abc_names: &[Option<String>]|
         -> Vec<RawStub> {
            let mut raw = Vec::new();
            for view in inv.packs() {
                let id = view.id();
                let ord = id.abc_ordinal() as usize;
                let Some(uid) = unique_map.get(ord).copied().flatten() else {
                    continue;
                };
                let Some(u_state) = unique[uid].as_ref() else {
                    continue;
                };
                let abc = &u_state.abc;
                let primary = view
                    .pack()
                    .traits
                    .first()
                    .and_then(|&index| abc.scripts.get(view.pack().script)?.traits.get(index));
                let (package, name, kind) = primary.map_or_else(
                    || (String::new(), "<script initializer>".into(), None),
                    |t| {
                        let pkg = pack_package_name(
                            abc,
                            u_state,
                            t.name,
                            opts.script_mode == ScriptMode::Pcode,
                        );
                        (pkg, trait_name(abc, t), Some(t.kind()))
                    },
                );
                raw.push(RawStub {
                    id,
                    abc_ordinal: id.abc_ordinal(),
                    unique_idx: uid,
                    script: view.pack().script,
                    pack_idx: id.pack(),
                    traits: view.pack().traits.clone(),
                    is_simple: view.pack().is_simple,
                    package,
                    name,
                    kind,
                    abc_name: abc_names.get(ord).cloned().flatten(),
                });
            }
            raw
        };

        let raw_old =
            collect_raw_stubs(&old_inventory, &dedup.old_unique_of_ordinal, &old_abc_names);
        let raw_new =
            collect_raw_stubs(&new_inventory, &dedup.new_unique_of_ordinal, &new_abc_names);

        let mut old_base_counts: HashMap<(String, String, Option<u8>), usize> = HashMap::new();
        let mut new_base_counts: HashMap<(String, String, Option<u8>), usize> = HashMap::new();
        for s in &raw_old {
            *old_base_counts
                .entry((s.package.clone(), s.name.clone(), s.kind))
                .or_insert(0) += 1;
        }
        for s in &raw_new {
            *new_base_counts
                .entry((s.package.clone(), s.name.clone(), s.kind))
                .or_insert(0) += 1;
        }

        let ensure_claimed_for = |inv: &InputView<'_>, ord: u32, uid: usize| {
            if let Some(u) = unique.get(uid).and_then(Option::as_ref) {
                let packs_for_abc: Vec<_> = inv
                    .packs()
                    .filter(|p| p.abc_id().ordinal == ord)
                    .map(|p| p.pack().clone())
                    .collect();
                let refs: Vec<&_> = packs_for_abc.iter().collect();
                let _ = u.claimed(&refs);
            }
        };

        type BaseGroupKey = (String, String, Option<u8>, Option<String>);
        let mut grouped: BTreeMap<BaseGroupKey, (Vec<PackStub>, Vec<PackStub>)> = BTreeMap::new();
        for (is_new, raw) in [(false, raw_old), (true, raw_new)] {
            for s in raw {
                let key_triple = (s.package, s.name, s.kind);
                let collides = old_base_counts.get(&key_triple).copied().unwrap_or(0) > 1
                    || new_base_counts.get(&key_triple).copied().unwrap_or(0) > 1;
                let tag = if collides { s.abc_name } else { None };
                let base_key = (key_triple.0, key_triple.1, key_triple.2, tag);
                let stub = PackStub {
                    id: s.id,
                    abc_ordinal: s.abc_ordinal,
                    unique_idx: s.unique_idx,
                    script: s.script,
                    pack_idx: s.pack_idx,
                    traits: s.traits,
                    is_simple: s.is_simple,
                };
                let entry = grouped.entry(base_key).or_default();
                if is_new {
                    entry.1.push(stub);
                } else {
                    entry.0.push(stub);
                }
            }
        }

        let mut old_stubs = BTreeMap::new();
        let mut new_stubs = BTreeMap::new();
        for ((package, name, kind, tag), (old_group, new_group)) in grouped {
            let make_key = |duplicate: usize| PackKey {
                package: package.clone(),
                name: name.clone(),
                kind,
                tag: tag.clone(),
                duplicate,
            };
            if old_group.len() <= 1 && new_group.len() <= 1 {
                if let Some(s) = old_group.into_iter().next() {
                    old_stubs.insert(make_key(0), s);
                }
                if let Some(s) = new_group.into_iter().next() {
                    new_stubs.insert(make_key(0), s);
                }
                continue;
            }
            for s in &old_group {
                if !s.is_simple && s.traits.is_empty() {
                    ensure_claimed_for(&old_inventory, s.abc_ordinal, s.unique_idx);
                }
            }
            for s in &new_group {
                if !s.is_simple && s.traits.is_empty() {
                    ensure_claimed_for(&new_inventory, s.abc_ordinal, s.unique_idx);
                }
            }
            let old_fps: Vec<ScriptFingerprint> = old_group
                .iter()
                .map(|s| stub_fingerprint(s, &unique))
                .collect();
            let new_fps: Vec<ScriptFingerprint> = new_group
                .iter()
                .map(|s| stub_fingerprint(s, &unique))
                .collect();
            let old_hashes: Vec<Option<[u8; 32]>> = old_fps
                .iter()
                .map(|fp| fp.exact.as_deref().map(crate::diff::digest::content))
                .collect();
            let new_hashes: Vec<Option<[u8; 32]>> = new_fps
                .iter()
                .map(|fp| fp.exact.as_deref().map(crate::diff::digest::content))
                .collect();

            let mut by_hash: BTreeMap<[u8; 32], (Vec<usize>, Vec<usize>)> = BTreeMap::new();
            for (oi, hash) in old_hashes.iter().enumerate() {
                if let Some(h) = *hash {
                    by_hash.entry(h).or_default().0.push(oi);
                }
            }
            for (ni, hash) in new_hashes.iter().enumerate() {
                if let Some(h) = *hash {
                    by_hash.entry(h).or_default().1.push(ni);
                }
            }

            let mut used_old = vec![false; old_group.len()];
            let mut used_new = vec![false; new_group.len()];
            let mut old_dup = vec![0usize; old_group.len()];
            let mut new_dup = vec![0usize; new_group.len()];
            let mut next_dup = 0usize;

            // Pass 1: exact content matches pair first, ordered by content hash for symmetry.
            for (_, (ois, nis)) in by_hash {
                for (&oi, &ni) in ois.iter().zip(&nis) {
                    used_old[oi] = true;
                    used_new[ni] = true;
                    old_dup[oi] = next_dup;
                    new_dup[ni] = next_dup;
                    next_dup += 1;
                }
            }

            // Pass 2: mutually unique best structural match among remaining duplicates.
            let rem_old: Vec<usize> = (0..old_group.len()).filter(|&i| !used_old[i]).collect();
            let rem_new: Vec<usize> = (0..new_group.len()).filter(|&i| !used_new[i]).collect();
            if !rem_old.is_empty() && !rem_new.is_empty() && (rem_old.len() > 1 || rem_new.len() > 1) {
                let mut best_for_old: UniqueBestMap<(usize, usize)> = HashMap::new();
                let mut best_for_new: UniqueBestMap<(usize, usize)> = HashMap::new();
                for &oi in &rem_old {
                    for &ni in &rem_new {
                        let score = fingerprint_overlap(&old_fps[oi], &new_fps[ni]);
                        if score == (0, 0) {
                            continue;
                        }
                        update_unique_best(&mut best_for_old, oi, ni, score);
                        update_unique_best(&mut best_for_new, ni, oi, score);
                    }
                }
                let mut matched: Vec<((Option<[u8; 32]>, Option<[u8; 32]>), usize, usize)> = Vec::new();
                for &oi in &rem_old {
                    let Some(ni) = unique_best_candidate(&best_for_old, oi) else {
                        continue;
                    };
                    if unique_best_candidate(&best_for_new, ni) != Some(oi) {
                        continue;
                    }
                    let ha = old_hashes[oi];
                    let hb = new_hashes[ni];
                    let key = if ha <= hb { (ha, hb) } else { (hb, ha) };
                    matched.push((key, oi, ni));
                }
                matched.sort_by_key(|&(k, oi, ni)| (k, oi, ni));
                for (_, oi, ni) in matched {
                    used_old[oi] = true;
                    used_new[ni] = true;
                    old_dup[oi] = next_dup;
                    new_dup[ni] = next_dup;
                    next_dup += 1;
                }
            }

            // Pass 3: pair any remaining items in ordinal order, then emit unmatched extras.
            let left_old: Vec<usize> = (0..old_group.len()).filter(|&i| !used_old[i]).collect();
            let left_new: Vec<usize> = (0..new_group.len()).filter(|&i| !used_new[i]).collect();
            let paired_left = left_old.len().min(left_new.len());
            for k in 0..paired_left {
                let oi = left_old[k];
                let ni = left_new[k];
                old_dup[oi] = next_dup;
                new_dup[ni] = next_dup;
                next_dup += 1;
            }
            for &oi in &left_old[paired_left..] {
                old_dup[oi] = next_dup;
                next_dup += 1;
            }
            for &ni in &left_new[paired_left..] {
                new_dup[ni] = next_dup;
                next_dup += 1;
            }

            for (stub, dup) in old_group.into_iter().zip(old_dup) {
                old_stubs.insert(make_key(dup), stub);
            }
            for (stub, dup) in new_group.into_iter().zip(new_dup) {
                new_stubs.insert(make_key(dup), stub);
            }
        }
        // Trailing stub fingerprints contain every unclaimed trait. Fill this before align so
        // empty-script fingerprints cannot suppress matching renamed, unrelated helper packs.
        ensure_claimed_traits(&old_inventory, &old_stubs, &unique);
        ensure_claimed_traits(&new_inventory, &new_stubs, &unique);

        let pairs = align::align(
            &old_stubs,
            &new_stubs,
            opts.rename_threshold_bps,
            parallel,
            |_, stub| stub_fingerprint(stub, &unique),
            |_, stub| stub_fingerprint(stub, &unique),
            |a, b| a.kind == b.kind,
        );

        let mut old_need_build: BTreeSet<PackKey> = BTreeSet::new();
        let mut new_need_build: BTreeSet<PackKey> = BTreeSet::new();
        let mut active_pairs: Vec<AlignedAs3> = Vec::new();

        for pair in pairs {
            match pair {
                Pair::Same(key) => {
                    if !matches_filter(opts, &key.display()) {
                        continue;
                    }
                    let a = &old_stubs[key];
                    let b = &new_stubs[key];
                    if a.unique_idx == b.unique_idx
                        && a.script == b.script
                        && a.pack_idx == b.pack_idx
                    {
                        // Lever L1 fast-identical hit: same unique parsed ABC + same pack coordinates.
                        continue;
                    }
                    old_need_build.insert(key.clone());
                    new_need_build.insert(key.clone());
                    active_pairs.push(AlignedAs3::SamePair(key.clone()));
                }
                Pair::Renamed(a_key, b_key, score) => {
                    if !matches_filter(opts, &a_key.display())
                        && !matches_filter(opts, &b_key.display())
                    {
                        continue;
                    }
                    old_need_build.insert(a_key.clone());
                    new_need_build.insert(b_key.clone());
                    active_pairs.push(AlignedAs3::Renamed(a_key.clone(), b_key.clone(), score));
                }
                Pair::Added(b_key) => {
                    if !matches_filter(opts, &b_key.display()) {
                        continue;
                    }
                    new_need_build.insert(b_key.clone());
                    active_pairs.push(AlignedAs3::Added(b_key.clone()));
                }
                Pair::Removed(a_key) => {
                    if !matches_filter(opts, &a_key.display()) {
                        continue;
                    }
                    old_need_build.insert(a_key.clone());
                    active_pairs.push(AlignedAs3::Removed(a_key.clone()));
                }
            }
        }

        let build_side_packs = |need: BTreeSet<PackKey>,
                                stubs: &BTreeMap<PackKey, PackStub>|
         -> BTreeMap<PackKey, PackEntry> {
            let keys: Vec<PackKey> = need.into_iter().collect();
            let build_one = |key: PackKey| -> (PackKey, PackEntry) {
                let stub = &stubs[&key];
                let u_state = unique[stub.unique_idx]
                    .as_ref()
                    .expect("unique ABC present");
                let entry = build_pack(
                    &u_state.abc,
                    u_state,
                    stub,
                    opts.script_mode == ScriptMode::Pcode,
                );
                (key, entry)
            };
            if parallel && keys.len() > 1 {
                keys.into_par_iter().map(build_one).collect()
            } else {
                keys.into_iter().map(build_one).collect()
            }
        };

        let (mut old_packs, mut new_packs) = if parallel {
            rayon::join(
                || build_side_packs(old_need_build, &old_stubs),
                || build_side_packs(new_need_build, &new_stubs),
            )
        } else {
            (
                build_side_packs(old_need_build, &old_stubs),
                build_side_packs(new_need_build, &new_stubs),
            )
        };

        align_helper_frame_events(&mut old_packs, &mut new_packs, &active_pairs);

        let index = Self {
            old_inventory,
            new_inventory,
            old_untraversable_sprites,
            new_untraversable_sprites,
            unique,
            old_packs,
            new_packs,
        };
        (index, active_pairs)
    }

    pub fn abc_of_pack(&self, pack: &PackEntry) -> &Abc {
        &self.unique[pack.unique_idx]
            .as_ref()
            .expect("unique ABC present")
            .abc
    }

    pub fn pools_of_pack(&self, pack: &PackEntry) -> &AbcFastPools {
        self.unique[pack.unique_idx]
            .as_ref()
            .expect("unique ABC present")
            .pools()
    }
}

/// Renders both p-code spellings from an already-decoded [`MethodGraph`], sparing the
/// second `decode_body` pass [`as3_pcode_both`] would spend. The rendering is identical to
/// [`as3_pcode_both`]; only the decode is skipped.
pub(in crate::diff) fn render_graph(
    abc: &Abc,
    pools: &AbcFastPools,
    graph: &MethodGraph,
    need_raw: bool,
    need_norm: bool,
) -> (Vec<String>, Vec<String>) {
    let render = |strict| {
        let names = if strict {
            &pools.raw_names
        } else {
            &pools.norm_names
        };
        let mut ids = MethodIds::from_graph(graph.iter().map(|&(method, _)| method));
        let mut local_priv = (!strict).then(crate::diff::pcode_norm::LocalPrivateNsMap::default);
        let mut lines = Vec::new();
        for (i, (method, decoded)) in graph.iter().enumerate() {
            if i != 0 {
                let mut sig = method_signature(abc, names, *method, strict);
                if let Some(map) = local_priv.as_mut() {
                    sig = map.rewrite_owned(sig);
                }
                lines.push(format!("referenced method {} {sig}", i - 1));
            }
            lines.extend(
                activation_traits(abc, pools, *method, strict, &mut ids, local_priv.as_mut())
                    .into_iter()
                    .map(|(line, _)| line),
            );
            if let Some((body, disasm)) = abc.body(*method).zip(decoded.as_ref()) {
                render_body(
                    &mut lines,
                    abc,
                    pools,
                    body,
                    disasm,
                    strict,
                    &mut ids,
                    local_priv.as_mut(),
                );
            } else if abc.methods.get(*method).is_none() {
                lines.push(format!("missing-method#{method}"));
            }
        }
        lines
    };
    (
        if need_raw { render(true) } else { Vec::new() },
        if need_norm { render(false) } else { Vec::new() },
    )
}

fn ensure_claimed_traits(
    inv: &InputView<'_>,
    stubs: &BTreeMap<PackKey, PackStub>,
    unique: &[Option<UniqueAbcState>],
) {
    let needed: BTreeSet<_> = stubs
        .values()
        .filter(|s| !s.is_simple && s.traits.is_empty())
        .map(|s| (s.abc_ordinal, s.unique_idx))
        .collect();
    for (ord, uid) in needed {
        if let Some(u) = unique.get(uid).and_then(Option::as_ref) {
            let packs_for_abc: Vec<_> = inv
                .packs()
                .filter(|p| p.abc_id().ordinal == ord)
                .map(|p| p.pack().clone())
                .collect();
            let refs: Vec<&_> = packs_for_abc.iter().collect();
            let _ = u.claimed(&refs);
        }
    }
}

fn enqueue_deobf_traits(
    abc: &Abc,
    traits: &[Trait],
    is_static: bool,
    script_index: i32,
    class_index: i32,
    queue: &mut VecDeque<(usize, bool, i32, i32)>,
    seen_classes: &mut BTreeSet<usize>,
) {
    for t in traits {
        match t.data {
            TraitData::Method { method, .. }
            | TraitData::Getter { method, .. }
            | TraitData::Setter { method, .. }
            | TraitData::Function { method, .. } => {
                queue.push_back((method, is_static, script_index, class_index));
            }
            TraitData::Class { class, .. } if seen_classes.insert(class) => {
                if let Some(inst) = abc.instances.get(class) {
                    queue.push_back((inst.iinit, false, script_index, class as i32));
                    enqueue_deobf_traits(
                        abc,
                        &inst.traits,
                        false,
                        script_index,
                        class as i32,
                        queue,
                        seen_classes,
                    );
                }
                if let Some(cls) = abc.classes.get(class) {
                    queue.push_back((cls.cinit, true, script_index, class as i32));
                    enqueue_deobf_traits(
                        abc,
                        &cls.traits,
                        true,
                        script_index,
                        class as i32,
                        queue,
                        seen_classes,
                    );
                }
            }
            _ => {}
        }
    }
}

fn deobfuscate_reachable_methods(abc: &mut Abc) {
    let mut queue = VecDeque::new();
    let mut seen_methods = BTreeSet::new();
    let mut seen_classes = BTreeSet::new();
    for (script, sc) in abc.scripts.iter().enumerate() {
        let script_index = script as i32;
        queue.push_back((sc.init, true, script_index, -1));
        enqueue_deobf_traits(
            abc,
            &sc.traits,
            false,
            script_index,
            -1,
            &mut queue,
            &mut seen_classes,
        );
    }
    while !queue.is_empty() {
        let mut wave = Vec::new();
        while let Some(item) = queue.pop_front() {
            if seen_methods.insert(item.0) {
                wave.push(item);
            }
        }
        if wave.is_empty() {
            break;
        }
        for &(method, is_static, script_index, class_index) in &wave {
            repair_invalid_jumps_and_remove_traps(
                abc,
                method,
                is_static,
                script_index,
                class_index,
            );
        }
        for (method, is_static, script_index, class_index) in wave {
            let Some(body) = abc.body(method) else {
                continue;
            };
            enqueue_deobf_traits(
                abc,
                &body.traits,
                is_static,
                script_index,
                class_index,
                &mut queue,
                &mut seen_classes,
            );
            let decoded = crate::diff::pcode_norm::decode_body(abc, body);
            for item in &decoded.items {
                if let Some(ins) = item.as_instruction().filter(|ins| ins.code == 0x40) {
                    if let Some(&nested_method) = ins.operands.first() {
                        if let Ok(nested_method) = usize::try_from(nested_method) {
                            queue.push_back((nested_method, is_static, script_index, class_index));
                        }
                    }
                }
            }
        }
    }
}


// ---------------------------------------------------------------------------
// Diff-local jump repair before main `remove_traps`
// ---------------------------------------------------------------------------

/// A decoded instruction in the repair view, with main opcode field names.
#[derive(Clone)]
struct RepairIns {
    addr: i64,
    len: i64,
    code: u8,
    name: &'static str,
    kinds: &'static [crate::abc::opcodes::Operand],
    ops: Vec<i64>,
}

impl RepairIns {
    fn is_if_type(&self) -> bool {
        (0x0c..=0x1a).contains(&self.code)
    }

    fn is_branch(&self) -> bool {
        self.is_if_type() || self.code == 0x1b
    }

    fn offsets(&self) -> Vec<i64> {
        let mut out = Vec::new();
        for (i, k) in self.kinds.iter().enumerate() {
            match k {
                crate::abc::opcodes::Operand::Offset => {
                    if let Some(&o) = self.ops.get(i) {
                        out.push(self.addr + self.len + o);
                    }
                }
                crate::abc::opcodes::Operand::CaseBaseoffset => {
                    if let Some(&o) = self.ops.get(i) {
                        out.push(self.addr + o);
                    }
                }
                crate::abc::opcodes::Operand::OptCaseOffsets => {
                    if let Some(rest) = self.ops.get(i + 1..) {
                        out.extend(rest.iter().map(|&o| self.addr + o));
                    }
                }
                _ => {}
            }
        }
        out
    }
}

fn repair_end(code: &[RepairIns]) -> i64 {
    code.last().map_or(0, |i| i.addr + i.len)
}

fn repair_adr2pos(code: &[RepairIns], addr: i64) -> Option<usize> {
    if addr < 0 {
        return None;
    }
    match code.binary_search_by_key(&addr, |i| i.addr) {
        Ok(p) => Some(p),
        Err(_) if addr == repair_end(code) => Some(code.len()),
        Err(_) => None,
    }
}

fn repair_adr2pos_nearest(code: &[RepairIns], addr: i64) -> Option<usize> {
    if addr < 0 {
        return None;
    }
    match code.binary_search_by_key(&addr, |i| i.addr) {
        Ok(p) => Some(p),
        Err(p) if addr < repair_end(code) => Some(p),
        Err(_) => None,
    }
}

fn has_damaged_repair_targets(code: &[RepairIns], exceptions: &[crate::abc::Exception]) -> bool {
    let end = repair_end(code);
    let on_instruction = |t: i64| t >= 0 && t < end && repair_adr2pos(code, t).is_some();
    let on_end = |t: i64| t >= 0 && t <= end && repair_adr2pos(code, t).is_some();
    let branch_damaged = code.iter().any(|ins| {
        ins.is_branch()
            && ins
                .offsets()
                .into_iter()
                .any(|t| !on_instruction(t))
    });
    branch_damaged
        || exceptions.iter().any(|e| {
            !on_instruction(e.start as i64)
                || !on_end(e.end as i64)
                || !on_instruction(e.target as i64)
        })
}

fn remove_repair_instruction(
    code: &mut Vec<RepairIns>,
    exceptions: &mut Vec<crate::abc::Exception>,
    pos: usize,
) {
    let rem = code[pos].addr;
    let count = code[pos].len;
    let upd = |ins_addr: i64, target: i64, ofs: i64| -> i64 {
        if target > rem && ins_addr < rem {
            ofs - count
        } else if target <= rem && ins_addr > rem {
            ofs + count
        } else {
            ofs
        }
    };
    for ins in code.iter_mut() {
        if ins.code == 0x1b {
            let a = ins.addr;
            if let Some(&o0) = ins.ops.first() {
                ins.ops[0] = upd(a, a + o0, o0);
            }
            for k in 2..ins.ops.len() {
                let ok = ins.ops[k];
                ins.ops[k] = upd(a, a + ok, ok);
            }
        } else if ins.is_if_type() {
            let target = ins.addr + ins.len + ins.ops[0];
            ins.ops[0] = upd(ins.addr, target, ins.ops[0]);
        }
        if ins.addr > rem {
            ins.addr -= count;
        }
    }
    for e in exceptions.iter_mut() {
        e.start = upd(-1, e.start as i64, e.start as i64) as usize;
        e.end = upd(-1, e.end as i64, e.end as i64) as usize;
        e.target = upd(-1, e.target as i64, e.target as i64) as usize;
    }
    code.remove(pos);
}

/// Drops branch/switch instructions whose targets do not land on an instruction boundary,
/// matching main `Code::fix_jumps` while relocating remaining offsets in place.
fn fix_repair_jumps(code: &mut Vec<RepairIns>, exceptions: &mut Vec<crate::abc::Exception>) {
    if code.is_empty() {
        return;
    }
    let end = repair_end(code);
    let mut bad: Vec<usize> = Vec::new();
    for (i, ins) in code.iter().enumerate() {
        if ins.is_branch() {
            for t in ins.offsets() {
                if t >= end || t < 0 || repair_adr2pos(code, t).is_none() {
                    bad.push(i);
                    break;
                }
            }
        }
    }
    for &i in bad.iter().rev() {
        remove_repair_instruction(code, exceptions, i);
    }
}

/// Re-encodes repaired instructions, relocating branch targets, cases and exception bounds
/// whenever an instruction's encoded length differs from its decoded length.
fn encode_repair_body(
    code: &[RepairIns],
    exceptions: &[crate::abc::Exception],
) -> (Vec<u8>, Vec<crate::abc::Exception>) {
    let enc = |x: &RepairIns, ops: Vec<i64>| -> Vec<u8> {
        crate::abc::asm::encode(&crate::abc::opcodes::Instruction {
            offset: x.addr as usize,
            len: x.len as usize,
            code: x.code,
            name: x.name,
            kinds: x.kinds,
            operands: ops,
        })
    };
    let mut new_addrs: Vec<i64> = Vec::with_capacity(code.len() + 1);
    new_addrs.push(0);
    let mut bytes = Vec::new();
    let mut changed = false;
    for (i, x) in code.iter().enumerate() {
        let b = enc(x, x.ops.clone());
        let len = b.len() as i64;
        bytes.extend_from_slice(&b);
        new_addrs.push(new_addrs[i] + len);
        if len != x.len || new_addrs[i] != x.addr {
            changed = true;
        }
    }
    let mut exceptions = exceptions.to_vec();
    if !changed {
        return (bytes, exceptions);
    }
    let end_old = repair_end(code);
    let end_new = new_addrs[code.len()];
    let remap = |old: i64| -> i64 {
        if old < 0 {
            old
        } else if old > end_old {
            end_new + (old - end_old)
        } else if let Some(p) = repair_adr2pos(code, old) {
            new_addrs[p]
        } else if let Some(p) = repair_adr2pos_nearest(code, old) {
            new_addrs[p]
        } else {
            end_new + (old - end_old)
        }
    };
    let mut out: Vec<u8> = Vec::with_capacity(end_new as usize);
    for (i, x) in code.iter().enumerate() {
        let at = x.addr;
        let start = new_addrs[i];
        let mut ops = x.ops.clone();
        for (k, kind) in x.kinds.iter().enumerate() {
            match kind {
                crate::abc::opcodes::Operand::Offset => {
                    if let Some(o) = ops.get(k).copied() {
                        ops[k] = remap(at + x.len + o) - new_addrs[i + 1];
                    }
                }
                crate::abc::opcodes::Operand::CaseBaseoffset => {
                    if let Some(o) = ops.get(k).copied() {
                        ops[k] = remap(at + o) - start;
                    }
                }
                crate::abc::opcodes::Operand::OptCaseOffsets => {
                    for j in k + 1..ops.len() {
                        let moved_to = remap(at + ops[j]);
                        ops[j] = moved_to - start;
                    }
                }
                _ => {}
            }
        }
        out.extend_from_slice(&enc(x, ops));
    }
    for e in &mut exceptions {
        e.start = remap(e.start as i64).max(0) as usize;
        e.end = remap(e.end as i64).max(0) as usize;
        e.target = remap(e.target as i64).max(0) as usize;
    }
    (out, exceptions)
}

/// Repairs invalid branch targets in a damaged method body before running main `remove_traps`,
/// leaving damaged bodies byte-identical when the jump repair alone changed nothing.
fn repair_invalid_jumps_and_remove_traps(
    abc: &mut Abc,
    method: usize,
    is_static: bool,
    script_index: i32,
    class_index: i32,
) {
    let Some(bi) = abc.body_of.get(method).copied().flatten() else {
        return;
    };
    let Some(body) = abc.bodies.get(bi) else {
        return;
    };
    let handlers: Vec<usize> = body.exceptions.iter().map(|e| e.target).collect();
    let dialect = crate::abc::opcodes::Dialect::of(abc.major, abc.minor);
    let (disasm, decode_error, overlap_error) =
        crate::diff::pcode_norm::raw::disassemble_checked_raw_parts(
            &body.code,
            &handlers,
            dialect,
        );
    if decode_error || disasm.items.iter().any(|item| item.is_raw()) {
        return;
    }
    // The shared trap remover reads and re-encodes scope indices as U30. For a high
    // getscopeobject byte that would consume the following opcode. Preserve the original.
    if disasm.items.iter().filter_map(|item| item.as_instruction()).any(|ins| {
        ins.code == 0x65 && ins.operands.first().is_some_and(|&index| index >= 128)
    }) {
        return;
    }
    let mut code: Vec<RepairIns> = disasm
        .items
        .iter()
        .filter_map(|item| match item {
            crate::diff::pcode_norm::raw::DisasmItem::Decoded(ins) => Some(RepairIns {
                addr: ins.offset as i64,
                len: ins.len as i64,
                code: ins.code,
                name: ins.name,
                kinds: ins.kinds,
                ops: ins.operands.clone(),
            }),
            crate::diff::pcode_norm::raw::DisasmItem::RawByte { .. } => None,
        })
        .collect();
    let mut exceptions = body.exceptions.clone();
    let damaged_targets = overlap_error || has_damaged_repair_targets(&code, &exceptions);
    if !damaged_targets {
        abc::decomp::deobf::remove_traps(abc, method, is_static, script_index, class_index);
        return;
    }
    fix_repair_jumps(&mut code, &mut exceptions);
    if has_damaged_repair_targets(&code, &exceptions) {
        return;
    }
    let (repaired_code, repaired_exceptions) = encode_repair_body(&code, &exceptions);
    let original_code = abc.bodies[bi].code.clone();
    let original_exceptions = abc.bodies[bi].exceptions.clone();
    let original_ints = abc.constants.ints.len();
    let original_doubles = abc.constants.doubles.len();
    let original_strings = abc.constants.strings.len();
    abc.bodies[bi].code = repaired_code.clone();
    abc.bodies[bi].exceptions = repaired_exceptions;
    let removed = abc::decomp::deobf::remove_traps(abc, method, is_static, script_index, class_index);
    // A damaged body may only be rewritten when trap removal changed something; a
    // repair-only rewrite must not alter the original bytes.
    if !removed || abc.bodies[bi].code == repaired_code {
        abc.bodies[bi].code = original_code;
        abc.bodies[bi].exceptions = original_exceptions;
        abc.constants.ints.truncate(original_ints);
        abc.constants.doubles.truncate(original_doubles);
        abc.constants.strings.truncate(original_strings);
    }
}

/// The structure entries of a pack in the form used for stable identity:
/// compiler-location metadata values are dropped via `structure_drift_key`, and automatic
/// slot ids (which follow declaration order) are stripped for keys whose layout may fold.
/// Everything else is already rendered with canonical names and resolved pool values, so the
/// result is independent of constant-pool and declaration ordinals.
fn normalized_structure(pack: &PackEntry) -> Vec<(String, String)> {
    pack.structure
        .iter()
        .map(|(key, raw)| {
            let value = if key.ends_with(" metadata") {
                pack.structure_drift_key
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| raw.clone())
            } else if pack.instance_slot_keys.contains(key) {
                strip_automatic_slot_marker(raw)
            } else {
                raw.clone()
            };
            (key.clone(), value)
        })
        .collect()
}

fn strip_automatic_slot_marker(value: &str) -> String {
    if let Some((head, tail)) = value.rsplit_once(" [slot ") {
        if tail
            .strip_suffix(']')
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        {
            return head.to_owned();
        }
    }
    value.to_owned()
}

fn structure_fingerprint(structure: &[(String, String)]) -> Option<u128> {
    if structure.is_empty() {
        return None;
    }
    let mut bytes = Vec::new();
    let mut out = CanonEncoder::new(&mut bytes, 6);
    out.u64(structure.len() as u64);
    for (key, value) in structure {
        out.text(key);
        out.text(value);
    }
    Some(crate::diff::digest::short(&bytes))
}

fn stub_fingerprint(stub: &PackStub, unique: &[Option<UniqueAbcState>]) -> ScriptFingerprint {
    let mut fp = ScriptFingerprint::default();
    let Some(u_state) = unique.get(stub.unique_idx).and_then(Option::as_ref) else {
        return fp;
    };
    let abc = &u_state.abc;
    let pools = u_state.pools();
    let pack = build_pack(abc, u_state, stub, false);
    let structure = normalized_structure(&pack);
    let structure_digest = structure_fingerprint(&structure);
    let mut bytes = Vec::new();
    {
        let mut out = CanonEncoder::new(&mut bytes, 3);
        out.u64(structure.len() as u64);
        for (key, value) in &structure {
            out.text(key);
            out.text(value);
        }
        out.u64(pack.units.len() as u64);
    }
    let mut unit = Vec::new();
    let has_methods = pack
        .units
        .iter()
        .any(|(key, unit)| matches!(key, UnitKey::Trait { .. }) && unit.has_body);
    for (key, entry) in &pack.units {
        let mut out = CanonEncoder::new(&mut bytes, 4);
        encode_unit_key(&mut out, key);
        out.text(&entry.signature);
        let mut local_priv = crate::diff::pcode_norm::LocalPrivateNsMap::default();
        encode_method_declaration(
            &mut out,
            abc,
            &pools.norm_names,
            entry.index,
            false,
            Some(&mut local_priv),
        );
        encode_metadata(
            &mut out,
            abc,
            owner_trait(abc, &entry.owner).map_or(&[], |t| t.metadata.as_slice()),
            false,
        );
        out.byte(u8::from(entry.has_body));
        if entry.has_body {
            unit.clear();
            let graph = method_graph(abc, pools, entry.index);
            if !has_methods || matches!(key, UnitKey::Trait { .. }) {
                for (_, decoded) in &graph {
                    if let Some(decoded) = decoded {
                        as3_body_fingerprint(
                            abc,
                            pools,
                            decoded,
                            &mut fp.opcodes,
                            &mut fp.constants,
                            &mut fp.immediates,
                        );
                    }
                }
            }
            encode_graph(abc, pools, &graph, false, &mut unit);
            out.bytes(&unit);
            fp.units.push(crate::diff::digest::short(&unit));
        }
    }
    // The structure is a pack-level identity token in the unit multiset, so duplicate packs
    // with identical method bodies but different top-level structure are distinguishable by
    // both exact bytes and structural overlap.
    if let Some(digest) = structure_digest {
        fp.units.push(digest);
    }
    if !pack.units.is_empty() {
        fp.exact = Some(bytes);
    }
    fp
}

fn encode_unit_key(out: &mut CanonEncoder<'_>, key: &UnitKey) {
    match key {
        UnitKey::ScriptInit => out.byte(0),
        UnitKey::ClassInit(class) => {
            out.byte(1);
            out.text(class);
        }
        UnitKey::InstanceInit(class) => {
            out.byte(2);
            out.text(class);
        }
        UnitKey::Trait {
            class,
            is_static,
            kind,
            name,
            duplicate,
        } => {
            out.byte(3);
            out.text(class);
            out.byte(u8::from(*is_static));
            out.byte(*kind);
            out.text(name);
            out.u64(*duplicate as u64);
        }
    }
}

fn pack_package_name(abc: &Abc, u_state: &UniqueAbcState, mn_idx: usize, strict: bool) -> String {
    if !strict && crate::diff::names::ns_kind_of(abc, mn_idx) == ns_kind::PRIVATE {
        let ns_idx = match abc.constants.multinames.get(mn_idx) {
            Some(abc::Multiname::QName { ns, .. }) => *ns,
            _ => 0,
        };
        if let Some(stem) = u_state.pools().norm_names.private_name(ns_idx) {
            return stem.to_owned();
        }
    }
    crate::diff::names::package_of(abc, mn_idx)
}

// ---------------------------------------------------------------------------
// Incomplete Scripts & Deep Sprites (Gaps 4.9 & 4.10)
// ---------------------------------------------------------------------------

/// Records uncomparable ABC scripts and untraversable deep sprites from the paired inventory.
pub(in crate::diff) fn record_incomplete_scripts(
    index: &As3PairIndex<'_>,
    report: &mut DiffReport,
) {
    super::pair_inventory::record_incomplete_views(
        &index.old_inventory,
        &index.new_inventory,
        &index.old_untraversable_sprites,
        &index.new_untraversable_sprites,
        report,
    );
}

// ---------------------------------------------------------------------------
// Signatures, Metadata & Pack Structure
// ---------------------------------------------------------------------------

fn fingerprint_overlap(a: &ScriptFingerprint, b: &ScriptFingerprint) -> (usize, usize) {
    let mut b_units: HashMap<u128, usize> = HashMap::new();
    for &u in &b.units {
        *b_units.entry(u).or_insert(0) += 1;
    }
    let mut shared_units = 0usize;
    for &u in &a.units {
        if let Some(count) = b_units.get_mut(&u).filter(|c| **c > 0) {
            *count -= 1;
            shared_units += 1;
        }
    }
    let mut shared_ops = 0usize;
    for (op, &ac) in &a.opcodes {
        if let Some(&bc) = b.opcodes.get(op) {
            shared_ops += ac.min(bc);
        }
    }
    (shared_units, shared_ops)
}

/// The best candidate for one key together with the highest score observed. A tie at that
/// score clears the candidate, but the score is kept so a later strictly higher score can
/// still restore a unique candidate.
struct UniqueBest<S> {
    best: S,
    candidate: Option<usize>,
}

type UniqueBestMap<S> = HashMap<usize, UniqueBest<S>>;

fn update_unique_best<S: Ord + Copy>(
    map: &mut UniqueBestMap<S>,
    key: usize,
    cand: usize,
    score: S,
) {
    match map.get_mut(&key) {
        None => {
            map.insert(key, UniqueBest {
                best: score,
                candidate: Some(cand),
            });
        }
        Some(slot) => {
            if score > slot.best {
                slot.best = score;
                slot.candidate = Some(cand);
            } else if score == slot.best {
                slot.candidate = None;
            }
        }
    }
}

fn unique_best_candidate<S>(map: &UniqueBestMap<S>, key: usize) -> Option<usize> {
    map.get(&key).and_then(|entry| entry.candidate)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum HelperRegId {
    Body([u8; 32]),
    Named(String),
}

fn helper_reg_identities(regs: &[crate::diff::frame_events::FrameRegistration]) -> BTreeSet<HelperRegId> {
    regs.iter()
        .map(|r| {
            let is_gen = r
                .method
                .strip_prefix("frame")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
            match (is_gen, r.body_hash) {
                (true, Some(h)) => HelperRegId::Body(h),
                _ => HelperRegId::Named(r.method.clone()),
            }
        })
        .collect()
}

fn helper_prefix_base(prefix: &str) -> &str {
    let trimmed = prefix.strip_suffix('.').unwrap_or(prefix);
    if let Some((base, suffix)) = trimmed.rsplit_once('#') {
        if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            return base;
        }
    }
    trimmed
}

fn helper_structure_tokens(structure: &BTreeMap<String, String>, prefix: &str) -> BTreeSet<(String, String)> {
    structure
        .iter()
        .filter_map(|(k, v)| {
            let rest = k.strip_prefix(prefix)?;
            // Ignore instance name when matching across renames.
            if rest == "instance name" {
                return None;
            }
            Some((rest.to_owned(), v.clone()))
        })
        .collect()
}

/// Aligns non-primary/helper classes inside paired packs so renaming or reordering a helper
/// class preserves its `frame_event_shifts` instead of losing or cross-matching them on raw
/// name/ordinal prefixes.
fn align_helper_frame_events(
    old_packs: &mut BTreeMap<PackKey, PackEntry>,
    new_packs: &mut BTreeMap<PackKey, PackEntry>,
    active_pairs: &[AlignedAs3],
) {
    for pair in active_pairs {
        let (old_key, new_key) = match pair {
            AlignedAs3::SamePair(k) => (k, k),
            AlignedAs3::Renamed(ok, nk, _) => (ok, nk),
            AlignedAs3::Added(_) | AlignedAs3::Removed(_) => continue,
        };
        let (Some(old_pack), Some(new_pack)) = (old_packs.get_mut(old_key), new_packs.get_mut(new_key))
        else {
            continue;
        };
        let (FrameEvents::Registered(old_map), FrameEvents::Registered(new_map)) =
            (&mut old_pack.frame_events, &mut new_pack.frame_events)
        else {
            continue;
        };

        // Count base names on each side so duplicate-named helper classes (`Helper.`, `Helper#2.`)
        // are aligned by identity rather than brittle ordinal.
        let mut old_base_counts: HashMap<String, usize> = HashMap::new();
        let mut new_base_counts: HashMap<String, usize> = HashMap::new();
        for k in old_map.keys().filter(|k| !k.is_empty()) {
            *old_base_counts.entry(helper_prefix_base(k).to_owned()).or_insert(0) += 1;
        }
        for k in new_map.keys().filter(|k| !k.is_empty()) {
            *new_base_counts.entry(helper_prefix_base(k).to_owned()).or_insert(0) += 1;
        }

        let needs_align = |k: &str, other: &BTreeMap<String, FrameClassEvents>| {
            if k.is_empty() {
                return false;
            }
            let base = helper_prefix_base(k);
            let dup = old_base_counts.get(base).copied().unwrap_or(0) > 1
                || new_base_counts.get(base).copied().unwrap_or(0) > 1;
            dup || !other.contains_key(k)
        };

        let old_keys: Vec<String> = old_map
            .keys()
            .filter(|k| needs_align(k, new_map))
            .cloned()
            .collect();
        let new_keys: Vec<String> = new_map
            .keys()
            .filter(|k| needs_align(k, old_map))
            .cloned()
            .collect();
        if old_keys.is_empty() || new_keys.is_empty() {
            continue;
        }

        let old_cands: Vec<(String, FrameClassEvents)> = old_keys
            .into_iter()
            .filter_map(|k| old_map.remove(&k).map(|v| (k, v)))
            .collect();
        let new_cands: Vec<(String, FrameClassEvents)> = new_keys
            .into_iter()
            .filter_map(|k| new_map.remove(&k).map(|v| (k, v)))
            .collect();

        let old_reg_ids: Vec<_> = old_cands
            .iter()
            .map(|(_, ev)| helper_reg_identities(&ev.registrations))
            .collect();
        let new_reg_ids: Vec<_> = new_cands
            .iter()
            .map(|(_, ev)| helper_reg_identities(&ev.registrations))
            .collect();
        let old_struct: Vec<_> = old_cands
            .iter()
            .map(|(p, _)| helper_structure_tokens(&old_pack.structure, p))
            .collect();
        let new_struct: Vec<_> = new_cands
            .iter()
            .map(|(p, _)| helper_structure_tokens(&new_pack.structure, p))
            .collect();

        let mut best_for_old: UniqueBestMap<(usize, usize)> = HashMap::new();
        let mut best_for_new: UniqueBestMap<(usize, usize)> = HashMap::new();
        for oi in 0..old_cands.len() {
            for ni in 0..new_cands.len() {
                let shared_regs = old_reg_ids[oi].intersection(&new_reg_ids[ni]).count();
                let shared_struct = old_struct[oi].intersection(&new_struct[ni]).count();
                let score = (shared_regs, shared_struct);
                if score == (0, 0) {
                    continue;
                }
                update_unique_best(&mut best_for_old, oi, ni, score);
                update_unique_best(&mut best_for_new, ni, oi, score);
            }
        }

        let mut matched: Vec<((String, String), usize, usize)> = Vec::new();
        for oi in 0..old_cands.len() {
            let Some(ni) = unique_best_candidate(&best_for_old, oi) else {
                continue;
            };
            if unique_best_candidate(&best_for_new, ni) != Some(oi) {
                continue;
            }
            let a = &old_cands[oi].1.name;
            let b = &new_cands[ni].1.name;
            let sym_key = if a <= b {
                (a.clone(), b.clone())
            } else {
                (b.clone(), a.clone())
            };
            matched.push((sym_key, oi, ni));
        }
        matched.sort_by(|a, b| a.0.cmp(&b.0));

        let mut used_old = vec![false; old_cands.len()];
        let mut used_new = vec![false; new_cands.len()];
        let mut old_slots: Vec<Option<FrameClassEvents>> =
            old_cands.into_iter().map(|(_, ev)| Some(ev)).collect();
        let mut new_slots: Vec<Option<FrameClassEvents>> =
            new_cands.into_iter().map(|(_, ev)| Some(ev)).collect();
        for (idx, (_, oi, ni)) in matched.into_iter().enumerate() {
            used_old[oi] = true;
            used_new[ni] = true;
            let aligned_key = format!("@aligned#{idx}");
            if let Some(ev) = old_slots[oi].take() {
                old_map.insert(aligned_key.clone(), ev);
            }
            if let Some(ev) = new_slots[ni].take() {
                new_map.insert(aligned_key, ev);
            }
        }
        // Leave unmatched candidates with distinct side-tagged keys so duplicate-ordinal
        // collisions never cross-pair unrelated classes.
        for (oi, ev) in old_slots.into_iter().enumerate() {
            if let Some(ev) = ev {
                old_map.insert(format!("@unmatched-old#{oi}"), ev);
            }
        }
        for (ni, ev) in new_slots.into_iter().enumerate() {
            if let Some(ev) = ev {
                new_map.insert(format!("@unmatched-new#{ni}"), ev);
            }
        }
    }
}

struct PendingMethod<'a> {
    t: &'a Trait,
    class: Option<(usize, String)>,
    is_static: bool,
    ordinal: usize,
    method_idx: usize,
    base_name: String,
    ns_qual: String,
    signature: String,
}

struct PackBuilder<'a> {
    abc: &'a Abc,
    names: &'a NameCache,
    resolver: &'a crate::diff::pcode_norm::SlotDispResolver,
    pools: &'a AbcFastPools,
    script: usize,
    strict: bool,
    entry: PackEntry,
    class_prefixes: BTreeSet<String>,
    seen_classes: BTreeSet<usize>,
    pending_methods: Vec<PendingMethod<'a>>,
}

fn build_pack(abc: &Abc, u_state: &UniqueAbcState, stub: &PackStub, strict: bool) -> PackEntry {
    let pools = u_state.pools();
    let names = if strict {
        &pools.raw_names
    } else {
        &pools.norm_names
    };
    let resolver = &pools.norm_resolver;
    let script = &abc.scripts[stub.script];
    let slots = effective_slots(&script.traits);
    let mut b = PackBuilder {
        abc,
        names,
        resolver,
        pools,
        script: stub.script,
        strict,
        entry: PackEntry {
            id: stub.id,
            deobfuscate: u_state.deobfuscate,
            unique_idx: stub.unique_idx,
            structure: BTreeMap::new(),
            structure_drift_key: BTreeMap::new(),
            units: BTreeMap::new(),
            frame_events: FrameEvents::Registered(BTreeMap::new()),
            instance_slot_keys: BTreeSet::new(),
        },
        pending_methods: Vec::new(),
        class_prefixes: BTreeSet::new(),
        seen_classes: BTreeSet::new(),
    };
    if stub.is_simple || stub.traits.is_empty() {
        b.method(
            UnitKey::ScriptInit,
            "script initializer".into(),
            Owner::Script {
                script: stub.script,
            },
            script.init,
            String::new(),
            RenderedMetadata {
                raw: String::new(),
                drift_key: String::new(),
            },
        );
    }
    if !stub.is_simple && stub.traits.is_empty() {
        if let Some(claimed) = u_state
            .claimed_traits
            .get()
            .and_then(|v| v.get(stub.script))
        {
            for (ordinal, t) in script.traits.iter().enumerate() {
                if !claimed.get(ordinal).copied().unwrap_or(false) {
                    b.trait_entry(t, None, false, ordinal, slots.as_deref());
                    if let TraitData::Class { class, .. } = t.data {
                        let prefix = b.class_prefix(t);
                        b.class(class, &prefix, t.name);
                    }
                }
            }
        }
    }
    for (position, &ordinal) in stub.traits.iter().enumerate() {
        let Some(t) = script.traits.get(ordinal) else {
            continue;
        };
        b.trait_entry(t, None, false, ordinal, slots.as_deref());
        if let TraitData::Class { class, .. } = t.data {
            let prefix = if position == 0 {
                String::new()
            } else {
                b.class_prefix(t)
            };
            b.class(class, &prefix, t.name);
        }
    }
    b.flush_pending_methods();
    b.entry
}

impl<'a> PackBuilder<'a> {
    // A package, a user namespace and an explicit namespace can all share a URI.
    // Keep their kinds in declaration keys and in names used to disambiguate moved methods.
    fn trait_qualifier(&self, t: &Trait) -> String {
        if let Some(abc::Multiname::QName { ns, .. }) = self.abc.constants.multinames.get(t.name) {
            if matches!(
                crate::diff::names::ns_kind_of(self.abc, t.name),
                ns_kind::NAMESPACE | ns_kind::EXPLICIT
            ) {
                return self.names.ns(*ns).to_owned();
            }
        }
        ns_qualifier(self.abc, self.names, t.name)
    }

    fn class_prefix(&mut self, t: &Trait) -> String {
        self.nested_class_prefix("", false, t)
    }

    fn nested_class_prefix(&mut self, parent_prefix: &str, is_static: bool, t: &Trait) -> String {
        let local = trait_name(self.abc, t);
        let qualifier = self.trait_qualifier(t);
        let scope = if is_static { "static " } else { "" };
        let base = if qualifier.is_empty() {
            format!("{parent_prefix}{scope}{local}")
        } else {
            format!("{parent_prefix}{scope}{qualifier}::{local}")
        };
        let mut prefix = format!("{base}.");
        let mut duplicate = 2;
        while !self.class_prefixes.insert(prefix.clone()) {
            prefix = format!("{base}#{duplicate}.");
            duplicate += 1;
        }
        prefix
    }

    fn method(
        &mut self,
        key: UnitKey,
        name: String,
        owner: Owner,
        index: usize,
        mut signature: String,
        meta: RenderedMetadata,
    ) {
        if !signature.is_empty() {
            signature.push(' ');
        }
        signature.push_str(&method_signature(self.abc, self.names, index, self.strict));
        let has_body = self.abc.body(index).is_some() || self.abc.methods.get(index).is_none();
        self.entry.units.insert(
            key,
            MethodEntry {
                owner,
                index,
                qualified: name.clone(),
                name,
                signature,
                metadata: meta.raw,
                drift_key: meta.drift_key,
                has_body,
            },
        );
    }

    fn trait_entry(
        &mut self,
        t: &'a Trait,
        class: Option<(usize, &str)>,
        is_static: bool,
        ordinal: usize,
        slots: Option<&[Option<usize>]>,
    ) {
        let prefix = class.map_or("", |(_, prefix)| prefix);
        let scope = if is_static { "static " } else { "" };
        let local = trait_name(self.abc, t);
        let accessor = match t.data {
            TraitData::Getter { .. } => "get ",
            TraitData::Setter { .. } => "set ",
            _ => "",
        };
        let ns_qual = self.trait_qualifier(t);
        let class_owner = class.map(|(ci, _)| (ci, is_static));
        let mut signature = trait_signature(
            self.abc,
            self.names,
            self.resolver,
            t,
            class_owner,
            self.strict,
        );
        append_slot_layout(&mut signature, t, ordinal, slots, self.strict);
        if let Some(method_idx) = t.method() {
            self.pending_methods.push(PendingMethod {
                t,
                class: class.map(|(ci, p)| (ci, p.to_owned())),
                is_static,
                ordinal,
                method_idx,
                base_name: format!("{prefix}{scope}{accessor}{local}"),
                ns_qual,
                signature,
            });
            return;
        }
        // Keep `structure` field keys free of `:` so unified-diff field parsers (`- <field>: <val>`)
        // never split inside namespace qualifiers while still distinguishing traits by namespace.
        let qualified_local = if ns_qual.is_empty() {
            local
        } else {
            let safe_ns = ns_qual.replace(':', "_");
            format!("{local} [{safe_ns}]")
        };
        let display = format!("{prefix}{scope}{accessor}{qualified_local}").replace(':', "_");
        let meta = metadata(self.abc, t);
        let mut field = format!("trait {display} ({})", t.kind_name());
        let mut duplicate = 1;
        while self.entry.structure.contains_key(&field) {
            duplicate += 1;
            field = format!("trait {display} ({}) #{duplicate}", t.kind_name());
        }
        // Instance slot/const ids and script-level automatic class slots both follow the
        // declaration order, so a reorder is layout noise only when every slot access that could
        // target them proved its receiver and resolved to the member name. An explicit non-zero
        // id is part of the layout contract and is never folded.
        let automatic_instance_slot = class
            .is_some_and(|(ci, _)| !is_static && self.resolver.instance_slots_foldable(ci))
            && matches!(
                t.data,
                TraitData::Slot { slot_id: 0, .. } | TraitData::Const { slot_id: 0, .. }
            );
        // An automatic script-level class id is only invisible layout noise when every
        // `getglobalslot`/`getglobalscope` reference in the script's own bodies proves the layout:
        // a body that falls back to a raw `slotN` renders the same text whichever id moved.
        let automatic_script_class = class.is_none()
            && matches!(t.data, TraitData::Class { slot_id: 0, .. })
            && self.resolver.script_global_slots_foldable(self.script);
        if automatic_instance_slot || automatic_script_class {
            self.entry.instance_slot_keys.insert(field.clone());
        }
        self.entry.structure.insert(
            field.clone(),
            format!(
                "{} {signature}",
                self.names.multiname(self.abc, t.name, !self.strict)
            ),
        );
        if !meta.raw.is_empty() {
            self.entry
                .structure
                .insert(format!("{field} metadata"), meta.raw);
            self.entry
                .structure_drift_key
                .insert(format!("{field} metadata"), meta.drift_key);
        }
    }

    fn flush_pending_methods(&mut self) {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for pm in &self.pending_methods {
            *counts.entry(pm.base_name.clone()).or_insert(0) += 1;
        }
        let mut used_display: HashMap<String, usize> = HashMap::new();
        let pending = std::mem::take(&mut self.pending_methods);
        for pm in pending {
            let (class_index, prefix) = pm
                .class
                .as_ref()
                .map_or((-1, ""), |(index, prefix)| (*index as i32, prefix.as_str()));
            let signature = pm.signature;
            let meta = metadata(self.abc, pm.t);
            let mut key = UnitKey::Trait {
                class: prefix.into(),
                is_static: pm.is_static,
                kind: pm.t.kind(),
                name: self.names.multiname(self.abc, pm.t.name, !self.strict),
                duplicate: 0,
            };
            let mut duplicate = 0;
            while self.entry.units.contains_key(&key) {
                duplicate += 1;
                if let UnitKey::Trait { duplicate: d, .. } = &mut key {
                    *d = duplicate;
                }
            }
            let collides = counts.get(&pm.base_name).copied().unwrap_or(0) > 1;
            let qualified = if pm.ns_qual.is_empty() {
                pm.base_name.clone()
            } else {
                let local = trait_name(self.abc, pm.t);
                let scope = if pm.is_static { "static " } else { "" };
                let accessor = match pm.t.data {
                    TraitData::Getter { .. } => "get ",
                    TraitData::Setter { .. } => "set ",
                    _ => "",
                };
                format!("{prefix}{scope}{accessor}{}::{local}", pm.ns_qual)
            };
            let base_disp = if collides { qualified.clone() } else { pm.base_name };
            let dup_disp = used_display.entry(base_disp.clone()).or_insert(0);
            let display = if *dup_disp == 0 {
                base_disp
            } else {
                format!("{base_disp} #{}", *dup_disp + 1)
            };
            *dup_disp += 1;
            let owner = Owner::Trait(TraitOwner {
                script: self.script,
                class: class_index,
                ordinal: pm.ordinal,
                is_static: pm.is_static,
            });
            self.method(key.clone(), display, owner, pm.method_idx, signature, meta);
            if let Some(entry) = self.entry.units.get_mut(&key) {
                entry.qualified = qualified;
            }
        }
    }

    fn class(&mut self, index: usize, prefix: &str, trait_name_idx: usize) {
        let Some((i, c)) = self
            .abc
            .instances
            .get(index)
            .zip(self.abc.classes.get(index))
        else {
            return;
        };
        if !self.seen_classes.insert(index) {
            return;
        }
        let flags = i.flags;
        let mut implements: Vec<_> = i
            .interfaces
            .iter()
            .map(|&x| name(self.abc, self.names, x, self.strict))
            .collect();
        implements.sort();
        self.entry.structure.extend([
            (
                format!("{prefix}extends"),
                name(self.abc, self.names, i.super_name, self.strict),
            ),
            (format!("{prefix}implements"), implements.join(", ")),
            (format!("{prefix}class flags"), format!("0x{flags:02x}")),
            (
                format!("{prefix}protected namespace"),
                self.names.ns(i.protected_ns).to_owned(),
            ),
        ]);
        let inst_name = self.names.multiname(self.abc, i.name, !self.strict);
        let tr_name = self.names.multiname(self.abc, trait_name_idx, !self.strict);
        if inst_name != tr_name {
            self.entry
                .structure
                .insert(format!("{prefix}instance name"), inst_name);
        }
        self.method(
            UnitKey::ClassInit(prefix.into()),
            format!("{prefix}class initializer"),
            Owner::ClassInit {
                script: self.script,
                class: index,
            },
            c.cinit,
            String::new(),
            RenderedMetadata {
                raw: String::new(),
                drift_key: String::new(),
            },
        );
        // Gap 1.17: always inspect interface `iinit` signature/flags even when bodyless.
        self.method(
            UnitKey::InstanceInit(prefix.into()),
            format!("{prefix}instance initializer"),
            Owner::InstanceInit {
                script: self.script,
                class: index,
            },
            i.iinit,
            String::new(),
            RenderedMetadata {
                raw: String::new(),
                drift_key: String::new(),
            },
        );
        for (is_static, traits) in [(true, &c.traits), (false, &i.traits)] {
            let slots_owned;
            let slots: Option<&[Option<usize>]> = if is_static {
                slots_owned = effective_slots(traits);
                slots_owned.as_deref()
            } else if let Some(inherited) = self.resolver.effective_instance_slots(index) {
                Some(inherited)
            } else if self.resolver.has_instance_slot_conflict(index) {
                None
            } else {
                slots_owned = effective_slots(traits);
                slots_owned.as_deref()
            };
            for (ordinal, t) in traits.iter().enumerate() {
                self.trait_entry(
                    t,
                    Some((index, prefix)),
                    is_static,
                    ordinal,
                    slots,
                );
                if let TraitData::Class { class: nested, .. } = t.data {
                    let nested_prefix = self.nested_class_prefix(prefix, is_static, t);
                    self.class(nested, &nested_prefix, t.name);
                }
            }
        }
        // Frame-event registration scan. Any unreadable registration degrades the whole
        // pack (`FrameEvents::None`): a pack that cannot vouch for its registrations makes
        // no shift assertions. The map key is the class's structure prefix, which a rebuild
        // keeps stable when it renames the class and its generated `frame<N>` handlers.
        if !matches!(self.entry.frame_events, FrameEvents::None) {
            match scan_frame_registrations(self.abc, self.pools, i.iinit, &i.traits) {
                Some(registrations) if registrations.is_empty() => {}
                Some(registrations) => {
                    let local = trait_name(
                        self.abc,
                        &Trait {
                            name: i.name,
                            attrs: 0,
                            data: TraitData::Class {
                                slot_id: 0,
                                class: index,
                            },
                            metadata: vec![],
                        },
                    );
                    let package = ns_qualifier(self.abc, self.names, i.name);
                    let name = if package.is_empty() {
                        local
                    } else {
                        format!("{package}.{local}")
                    };
                    let FrameEvents::Registered(map) = &mut self.entry.frame_events else {
                        unreachable!("checked above");
                    };
                    let entry = map
                        .entry(prefix.to_owned())
                        .or_insert_with(|| FrameClassEvents {
                            name,
                            registrations: Vec::new(),
                        });
                    entry.registrations.extend(registrations);
                    entry.registrations.sort();
                    entry.registrations.dedup();
                }
                None => self.entry.frame_events = FrameEvents::None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::abc::{Class, Constants, Instance, MethodInfo, Multiname, Namespace, Script};
    use crate::export::inspection::inventory::{AbcId, PassToken};
    use crate::export::inspection::{InputId, PackId};

    fn stub(ordinals: Vec<usize>) -> PackStub {
        let abc_id = AbcId {
            input: InputId(0),
            tag_path: vec![0],
            ordinal: 0,
        };
        PackStub {
            id: PackId::new(&abc_id, 0, 0, PassToken::next_pass()),
            abc_ordinal: 0,
            unique_idx: 0,
            script: 0,
            pack_idx: 0,
            traits: ordinals,
            is_simple: true,
        }
    }

    fn pack(abc: &Abc, ordinals: Vec<usize>) -> PackEntry {
        let state = UniqueAbcState::new(Arc::new(abc.clone()));
        build_pack(&state.abc, &state, &stub(ordinals), false)
    }

    fn class_trait(name: usize, slot_id: usize) -> Trait {
        Trait {
            name,
            attrs: 0,
            data: TraitData::Class { slot_id, class: 0 },
            metadata: vec![],
        }
    }

    fn base_abc() -> Abc {
        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![
                String::new(),
                "HelperA".into(),
                "HelperB".into(),
                "field".into(),
            ],
            namespaces: vec![Namespace { kind: 0, name: 0 }],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 0, name: 1 },
                Multiname::QName { attr: false, ns: 0, name: 2 },
                Multiname::QName { attr: false, ns: 0, name: 3 },
            ],
            ..Constants::default()
        };
        abc.methods = vec![MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        }];
        abc
    }

    #[test]
    fn duplicate_helper_names_keep_separate_structures_and_initializers() {
        let mut abc = base_abc();
        let traits = (0..3).map(|class| {
            let name = if class == 0 { 1 } else { 2 };
            abc.instances.push(Instance { name, super_name: 0, flags: class as u8, protected_ns: 0, interfaces: vec![], iinit: 0, traits: vec![] });
            abc.classes.push(Class { cinit: 0, traits: vec![] });
            Trait { name, attrs: 0, data: TraitData::Class { slot_id: 0, class }, metadata: vec![] }
        }).collect();
        abc.scripts.push(Script { init: 0, traits });
        let entry = pack(&abc, vec![0, 1, 2]);
        for (prefix, flags) in [("HelperB.", "0x01"), ("HelperB#2.", "0x02")] {
            assert_eq!(entry.structure[&format!("{prefix}class flags")], flags);
            assert!(entry.units.contains_key(&UnitKey::InstanceInit(prefix.into())));
        }
    }

    #[test]
    fn automatic_script_class_slots_fold_across_reordering() {
        // Two automatic helper classes at script level: their `slot 0` ids follow declaration
        // order, so a reorder is layout noise in exactly the way an instance slot is.
        let mut forward = base_abc();
        forward.scripts = vec![Script {
            init: 0,
            traits: vec![class_trait(1, 0), class_trait(2, 0)],
        }];
        let mut reversed = base_abc();
        reversed.scripts = vec![Script {
            init: 0,
            traits: vec![class_trait(2, 0), class_trait(1, 0)],
        }];

        let a = pack(&forward, vec![0, 1]);
        let b = pack(&reversed, vec![0, 1]);

        let key_a = "trait HelperA (class)";
        let key_b = "trait HelperB (class)";
        for entry in [&a, &b] {
            assert!(entry.instance_slot_keys.contains(key_a), "{:?}", entry.instance_slot_keys);
            assert!(entry.instance_slot_keys.contains(key_b), "{:?}", entry.instance_slot_keys);
        }
        // Same trait, same text prefix, only the automatic id moved.
        assert!(a.structure[key_a].ends_with(" [slot 1]"), "{}", a.structure[key_a]);
        assert!(a.structure[key_b].ends_with(" [slot 2]"), "{}", a.structure[key_b]);
        assert!(b.structure[key_a].ends_with(" [slot 2]"), "{}", b.structure[key_a]);
        assert!(b.structure[key_b].ends_with(" [slot 1]"), "{}", b.structure[key_b]);
    }

    #[test]
    fn explicit_script_class_slots_are_never_folded() {
        let mut abc = base_abc();
        abc.scripts = vec![Script {
            init: 0,
            traits: vec![class_trait(1, 4), class_trait(2, 5)],
        }];
        let entry = pack(&abc, vec![0, 1]);
        assert!(entry.instance_slot_keys.is_empty(), "{:?}", entry.instance_slot_keys);
        assert!(entry.structure["trait HelperA (class)"].ends_with(" [slot 4]"));
        assert!(entry.structure["trait HelperB (class)"].ends_with(" [slot 5]"));
    }

    #[test]
    fn instance_automatic_slots_stay_foldable() {
        // The existing instance-slot rule the script-level rule mirrors.
        let mut abc = base_abc();
        abc.instances = vec![Instance {
            name: 1,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit: 0,
            traits: vec![Trait {
                name: 3,
                attrs: 0,
                data: TraitData::Slot {
                    slot_id: 0,
                    type_name: 0,
                    value: None,
                },
                metadata: vec![],
            }],
        }];
        abc.classes = vec![Class {
            cinit: 0,
            traits: vec![],
        }];
        abc.scripts = vec![Script {
            init: 0,
            traits: vec![class_trait(1, 0)],
        }];
        let entry = pack(&abc, vec![0]);
        assert!(entry.instance_slot_keys.contains("trait field (slot)"));
    }

    #[test]
    fn unique_best_clears_on_ties_and_recovers_only_above_the_tie() {
        let mut map: UniqueBestMap<(usize, usize)> = HashMap::new();
        // A lower tie clears the candidate...
        update_unique_best(&mut map, 0, 10, (1, 1));
        assert_eq!(unique_best_candidate(&map, 0), Some(10));
        update_unique_best(&mut map, 0, 11, (1, 1));
        assert_eq!(unique_best_candidate(&map, 0), None);
        // ...and a later score still below the tied best cannot restore it.
        update_unique_best(&mut map, 0, 12, (0, 8));
        assert_eq!(unique_best_candidate(&map, 0), None);
        // A strictly higher score restores a unique candidate.
        update_unique_best(&mut map, 0, 13, (2, 2));
        assert_eq!(unique_best_candidate(&map, 0), Some(13));
        // A later strictly lower score leaves that candidate in place.
        update_unique_best(&mut map, 0, 14, (0, 1));
        assert_eq!(unique_best_candidate(&map, 0), Some(13));

        // A tie at the highest score returns None: two equal top candidates must not be
        // resolved by insertion order.
        let mut map = HashMap::new();
        update_unique_best(&mut map, 1, 20, (3, 3));
        update_unique_best(&mut map, 1, 21, (3, 3));
        assert_eq!(unique_best_candidate(&map, 1), None);
        // Lower scores after a high tie stay cleared.
        update_unique_best(&mut map, 1, 22, (2, 2));
        assert_eq!(unique_best_candidate(&map, 1), None);
        // A still higher unique score clears the tie and becomes the best.
        update_unique_best(&mut map, 1, 23, (4, 4));
        assert_eq!(unique_best_candidate(&map, 1), Some(23));
        // A tie at that new high score clears again.
        update_unique_best(&mut map, 1, 24, (4, 4));
        assert_eq!(unique_best_candidate(&map, 1), None);
        // Unknown keys stay absent.
        assert_eq!(unique_best_candidate(&map, 99), None);
    }

    #[test]
    fn deobfuscate_reachable_methods_visits_activation_class_traits_and_repairs_jumps() {
        let trapped = vec![
            0xd0, 0x30, 0x26, 0x11, 0x03, 0x00, 0x00, 0x24, 99, 0x29, 0x24, 42, 0x48,
        ];
        let clean = vec![0xd0, 0x30, 0x24, 42, 0x48];
        // Broken mid-instruction `iftrue +2` (target lands inside `iftrue +3` at offset 8) before
        // the trapped sequence; `fix_jumps` drops it first so `remove_traps` does not abort,
        // matching `method::prepare_code`.
        let mut bad_jump_plus_trap = vec![0xd0, 0x30, 0x11, 0x02, 0x00, 0x00];
        bad_jump_plus_trap.extend_from_slice(&trapped[2..]);

        let mut abc = base_abc();
        let add_method = |abc: &mut Abc, code: Vec<u8>, traits: Vec<Trait>| -> usize {
            let idx = abc.methods.len();
            abc.methods.push(MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            });
            abc.body_of.push(Some(abc.bodies.len()));
            abc.bodies.push(crate::abc::MethodBody {
                method: idx,
                max_stack: 4,
                max_regs: 4,
                init_scope_depth: 0,
                max_scope_depth: 2,
                code,
                exceptions: vec![],
                traits,
            });
            idx
        };

        // Give method 0 (script.init) a body first.
        abc.body_of = vec![Some(0)];
        abc.bodies = vec![crate::abc::MethodBody {
            method: 0,
            max_stack: 4,
            max_regs: 4,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code: vec![0x47],
            exceptions: vec![],
            traits: vec![],
        }];
        let inner_iinit = add_method(&mut abc, trapped.clone(), vec![]);
        let inner_cinit = add_method(&mut abc, vec![0x47], vec![]);
        let inner_static_run = add_method(&mut abc, bad_jump_plus_trap, vec![]);
        let inner_class_idx = abc.instances.len();
        abc.instances.push(Instance {
            name: 1,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit: inner_iinit,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit: inner_cinit,
            traits: vec![Trait {
                name: 3,
                attrs: 0,
                data: TraitData::Method {
                    disp_id: 0,
                    method: inner_static_run,
                },
                metadata: vec![],
            }],
        });
        abc.bodies[0].traits.push(Trait {
            name: 1,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: inner_class_idx,
            },
            metadata: vec![],
        });
        abc.scripts = vec![Script {
            init: 0,
            traits: vec![],
        }];

        deobfuscate_reachable_methods(&mut abc);
        assert_eq!(abc.body(inner_iinit).unwrap().code, clean);
        assert_eq!(abc.body(inner_static_run).unwrap().code, clean);
    }

    fn library_method(abc: &mut Abc, code: Vec<u8>) -> usize {
        let index = abc.methods.len();
        abc.methods.push(MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        abc.body_of.push(Some(abc.bodies.len()));
        abc.bodies.push(crate::abc::MethodBody {
            method: index,
            max_stack: 4,
            max_regs: 4,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code,
            exceptions: vec![],
            traits: vec![],
        });
        index
    }

    fn script_class_trait(name: usize, class: usize) -> Trait {
        Trait {
            name,
            attrs: 0,
            data: TraitData::Class { slot_id: 0, class },
            metadata: vec![],
        }
    }

    fn method_trait(name: usize, method: usize) -> Trait {
        Trait {
            name,
            attrs: 0,
            data: TraitData::Method { disp_id: 0, method },
            metadata: vec![],
        }
    }

    fn class_instance(name: usize, iinit: usize) -> Instance {
        Instance {
            name,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        }
    }

    /// `HelperA` and `HelperB` are script-level classes whose automatic slot ids follow
    /// declaration order, and a closure reads global slot 1. Nothing seeds the closure's script
    /// directly: only the attribution the resolver propagates through `newfunction` lets the
    /// normalized view name the class instead of printing the raw id, which is what makes the
    /// rebinding visible at all.
    fn slot_reading_abc(reversed: bool) -> (Abc, usize) {
        let mut abc = base_abc();
        abc.methods.clear();
        let init = library_method(&mut abc, vec![0x47]);
        let cinit_a = library_method(&mut abc, vec![0x47]);
        let iinit_a = library_method(&mut abc, vec![0x47]);
        let cinit_b = library_method(&mut abc, vec![0x47]);
        let iinit_b = library_method(&mut abc, vec![0x47]);
        // getglobalscope; getglobalslot 1; returnvoid
        let closure = library_method(&mut abc, vec![0x64, 0x6e, 1, 0x48]);
        // newfunction <closure>; returnvoid
        let run = library_method(&mut abc, vec![0x40, closure as u8, 0x48]);
        abc.instances.push(class_instance(1, iinit_a));
        abc.instances.push(class_instance(2, iinit_b));
        abc.classes.push(Class {
            cinit: cinit_a,
            traits: vec![method_trait(3, run)],
        });
        abc.classes.push(Class {
            cinit: cinit_b,
            traits: vec![],
        });
        abc.scripts.push(Script {
            init,
            traits: if reversed {
                vec![script_class_trait(2, 1), script_class_trait(1, 0)]
            } else {
                vec![script_class_trait(1, 0), script_class_trait(2, 1)]
            },
        });
        (abc, closure)
    }

    #[test]
    fn a_closure_reads_the_global_slot_of_the_script_that_owns_it() {
        for (reversed, expected) in [(false, "HelperA"), (true, "HelperB")] {
            let (abc, closure) = slot_reading_abc(reversed);
            let pools = AbcFastPools::new(&abc);
            assert!(
                pools.norm_resolver.script_global_slots_foldable(0),
                "a resolvable layout must stay foldable"
            );
            let (_, normalized) = as3_pcode_both(&abc, &pools, closure, false, true);
            let line = normalized
                .iter()
                .find(|line| line.contains("getglobalslot"))
                .unwrap_or_else(|| panic!("no getglobalslot line in {normalized:?}"));
            assert!(line.contains("slot<"), "{line}");
            assert!(line.contains(expected), "{line}");
        }
    }

    #[test]
    fn closure_global_slot_rebinding_reaches_the_method_report() {
        use crate::diff::{diff_swfs, DiffKind, DiffLine, DiffOptions, ScriptChange, SemanticVerdict};
        use crate::export::Kind;
        use crate::tags::{code, Tag};

        let movie = |reversed, slot, direct| {
            let (mut abc, closure) = slot_reading_abc(reversed);
            abc.constants.namespaces.push(Namespace { kind: crate::abc::ns_kind::PACKAGE, name: 0 });
            for name in &mut abc.constants.multinames[1..] {
                if let Multiname::QName { ns, .. } = name {
                    *ns = 1;
                }
            }
            abc.bodies[abc.body_of[closure].unwrap()].code = if direct {
                vec![0x6e, slot, 0x48]
            } else {
                vec![0x64, 0x6c, slot, 0x48]
            };
            let mut data = vec![0; 5];
            data.extend(abc.to_bytes());
            crate::Swf::new(10, Default::default(), 24.0, 1, vec![Tag::new(code::DO_ABC2, data)])
        };
        let opts = DiffOptions { kinds: [DiffKind::Export(Kind::Scripts)].into(), ..Default::default() };
        for direct in [true, false] {
            let old = movie(false, 1, direct);
            let rebound = diff_swfs(&old, &movie(true, 1, direct), &opts).unwrap();
            let unit = rebound.scripts.iter().find_map(|script| {
                let ScriptChange::Modified { units, .. } = &script.change else { return None };
                units.iter().find(|unit| matches!(unit.verdict, SemanticVerdict::Changed { body: true, .. }))
            }).unwrap_or_else(|| panic!("direct={direct}: {rebound:#?}"));
            let lines = unit.views.iter().flat_map(|view| &view.hunks).flat_map(|hunk| &hunk.lines);
            assert!(lines.clone().any(|line| matches!(line, DiffLine::Delete(s) if s.contains("HelperA"))), "{unit:#?}");
            assert!(lines.into_iter().any(|line| matches!(line, DiffLine::Insert(s) if s.contains("HelperB"))), "{unit:#?}");
            let moved = diff_swfs(&old, &movie(true, 2, direct), &opts).unwrap();
            assert!(!moved.has_differences(), "{moved:#?}");
        }
    }

    /// The same two script-level class traits, but the slot-reading closure is also created by a
    /// method of a class in another script. Its global slot 1 is then unprovable, so the fold has
    /// to hand the reorder back to the report instead of swallowing it.
    fn shared_closure_abc(shared: bool) -> Abc {
        let mut abc = base_abc();
        abc.methods.clear();
        let init_a = library_method(&mut abc, vec![0x47]);
        let init_b = library_method(&mut abc, vec![0x47]);
        // getglobalscope; getglobalslot 1; returnvoid
        let closure = library_method(&mut abc, vec![0x64, 0x6e, 1, 0x48]);
        let cinit_a = library_method(&mut abc, vec![0x47]);
        let iinit_a = library_method(&mut abc, vec![0x47]);
        let cinit_b = library_method(&mut abc, vec![0x47]);
        let iinit_b = library_method(&mut abc, vec![0x47]);
        let cinit_c = library_method(&mut abc, vec![0x47]);
        let iinit_c = library_method(&mut abc, vec![0x47]);
        let run_a = library_method(&mut abc, vec![0x40, closure as u8, 0x48]);
        let run_c = library_method(
            &mut abc,
            if shared {
                vec![0x40, closure as u8, 0x48]
            } else {
                vec![0x47]
            },
        );
        abc.instances.push(class_instance(1, iinit_a));
        abc.instances.push(class_instance(2, iinit_b));
        abc.instances.push(class_instance(1, iinit_c));
        abc.classes.push(Class {
            cinit: cinit_a,
            traits: vec![method_trait(3, run_a)],
        });
        abc.classes.push(Class {
            cinit: cinit_b,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit: cinit_c,
            traits: vec![method_trait(3, run_c)],
        });
        abc.scripts.push(Script {
            init: init_a,
            traits: vec![script_class_trait(1, 0), script_class_trait(2, 1)],
        });
        abc.scripts.push(Script {
            init: init_b,
            traits: vec![script_class_trait(2, 2)],
        });
        abc
    }

    #[test]
    fn an_ambiguous_closure_reference_stops_the_script_class_slot_fold() {
        let keys = ["trait HelperA (class)", "trait HelperB (class)"];
        let foldable = pack(&shared_closure_abc(false), vec![0, 1]);
        for key in keys {
            assert!(
                foldable.instance_slot_keys.contains(key),
                "{key} missing from {:?}",
                foldable.instance_slot_keys
            );
        }
        let ambiguous = pack(&shared_closure_abc(true), vec![0, 1]);
        for key in keys {
            assert!(
                !ambiguous.instance_slot_keys.contains(key),
                "{key} folded in {:?}",
                ambiguous.instance_slot_keys
            );
        }
    }

    #[test]
    fn r04_and_r06_instance_slot_with_noop_label_and_branch_merge() {
        use crate::diff::{diff_swfs, DiffKind, DiffOptions};
        use crate::export::Kind;
        use crate::tags::{code, Tag};

        let make = |swap_fields: bool, read_slot: u8, branch_merge: bool| {
            let mut abc = base_abc();
            abc.methods.clear();
            abc.constants.namespaces.push(Namespace {
                kind: crate::abc::ns_kind::PACKAGE,
                name: 0,
            });
            for name in &mut abc.constants.multinames[1..] {
                if let Multiname::QName { ns, .. } = name {
                    *ns = 1;
                }
            }
            let init = library_method(&mut abc, vec![0x47]);
            let cinit = library_method(&mut abc, vec![0x47]);
            let iinit = library_method(&mut abc, vec![0x47]);
            // Either no-op `label` (0x09) or real branch target `jump +0 -> label` before `getslot`.
            let run_code = if branch_merge {
                vec![0xd0, 0x10, 0x00, 0x00, 0x00, 0x09, 0x6c, read_slot, 0x48]
            } else {
                vec![0xd0, 0x09, 0x6c, read_slot, 0x48]
            };
            let run = library_method(&mut abc, run_code);
            let slot_t = |name: usize| Trait {
                name,
                attrs: 0,
                data: TraitData::Slot {
                    slot_id: 0,
                    type_name: 0,
                    value: None,
                },
                metadata: vec![],
            };
            let mut inst = class_instance(1, iinit);
            inst.traits = if swap_fields {
                vec![slot_t(2), slot_t(1), method_trait(3, run)]
            } else {
                vec![slot_t(1), slot_t(2), method_trait(3, run)]
            };
            abc.instances.push(inst);
            abc.classes.push(Class { cinit, traits: vec![] });
            abc.scripts.push(Script {
                init,
                traits: vec![script_class_trait(1, 0)],
            });
            let mut data = vec![0; 5];
            data.extend(abc.to_bytes());
            crate::Swf::new(
                10,
                Default::default(),
                24.0,
                1,
                vec![Tag::new(code::DO_ABC2, data)],
            )
        };
        let opts = DiffOptions {
            kinds: [DiffKind::Export(Kind::Scripts)].into(),
            ..Default::default()
        };

        // R04 (no-op label): swap Alpha/Beta while reading fixed slot 1 -> MUST report Modified.
        let r04_noop = diff_swfs(&make(false, 1, false), &make(true, 1, false), &opts).unwrap();
        assert!(r04_noop.has_differences(), "{r04_noop:#?}");

        // R04 (real branch merge): receiver unproven -> structure slots are NOT folded -> MUST report Modified.
        let r04_merge = diff_swfs(&make(false, 1, true), &make(true, 1, true), &opts).unwrap();
        assert!(r04_merge.has_differences(), "{r04_merge:#?}");

        // R06 (no-op label): swap Alpha/Beta AND update read slot 1 -> 2 -> pure renumbering suppressed.
        let r06_synced = diff_swfs(&make(false, 1, false), &make(true, 2, false), &opts).unwrap();
        assert!(!r06_synced.has_differences(), "{r06_synced:#?}");
    }

    #[test]
    fn r05_subclass_reading_inherited_slot_detects_base_field_swap() {
        use crate::diff::{diff_swfs, DiffKind, DiffLine, DiffOptions, ScriptChange};
        use crate::export::Kind;
        use crate::tags::{code, Tag};

        let make = |swap_base: bool| {
            let mut abc = base_abc();
            abc.methods.clear();
            let ns = abc.constants.namespaces.len();
            abc.constants.namespaces.push(Namespace {
                kind: crate::abc::ns_kind::PACKAGE,
                name: 0,
            });
            for name in &mut abc.constants.multinames[1..] {
                if let Multiname::QName { ns: n, .. } = name {
                    *n = ns;
                }
            }
            let base_s = abc.constants.strings.len();
            abc.constants.strings.push("Base".into());
            let sub_s = abc.constants.strings.len();
            abc.constants.strings.push("Sub".into());
            let base_mn = abc.constants.multinames.len();
            abc.constants.multinames.push(Multiname::QName {
                attr: false,
                ns,
                name: base_s,
            });
            let sub_mn = abc.constants.multinames.len();
            abc.constants.multinames.push(Multiname::QName {
                attr: false,
                ns,
                name: sub_s,
            });

            let init = library_method(&mut abc, vec![0x47]);
            let cinit_b = library_method(&mut abc, vec![0x47]);
            let iinit_b = library_method(&mut abc, vec![0x47]);
            let cinit_s = library_method(&mut abc, vec![0x47]);
            let iinit_s = library_method(&mut abc, vec![0x47]);
            let run = library_method(&mut abc, vec![0xd0, 0x6c, 1, 0x48]);
            let slot_t = |name: usize| Trait {
                name,
                attrs: 0,
                data: TraitData::Slot {
                    slot_id: 0,
                    type_name: 0,
                    value: None,
                },
                metadata: vec![],
            };
            let mut base = class_instance(base_mn, iinit_b);
            base.traits = if swap_base {
                vec![slot_t(2), slot_t(1)]
            } else {
                vec![slot_t(1), slot_t(2)]
            };
            let mut sub = class_instance(sub_mn, iinit_s);
            sub.super_name = base_mn;
            sub.traits = vec![method_trait(3, run)];

            abc.instances.extend([base, sub]);
            abc.classes.extend([
                Class { cinit: cinit_b, traits: vec![] },
                Class { cinit: cinit_s, traits: vec![] },
            ]);
            abc.scripts.push(Script {
                init,
                traits: vec![script_class_trait(base_mn, 0), script_class_trait(sub_mn, 1)],
            });
            let mut data = vec![0; 5];
            data.extend(abc.to_bytes());
            crate::Swf::new(
                10,
                Default::default(),
                24.0,
                1,
                vec![Tag::new(code::DO_ABC2, data)],
            )
        };
        let opts = DiffOptions {
            kinds: [DiffKind::Export(Kind::Scripts)].into(),
            ..Default::default()
        };
        let report = diff_swfs(&make(false), &make(true), &opts).unwrap();
        assert!(report.has_differences(), "{report:#?}");
        let lines: Vec<_> = report
            .scripts
            .iter()
            .filter_map(|s| match &s.change {
                ScriptChange::Modified { units, .. } => Some(units),
                _ => None,
            })
            .flatten()
            .flat_map(|u| &u.views)
            .flat_map(|v| &v.hunks)
            .flat_map(|h| &h.lines)
            .collect();
        assert!(
            lines
                .iter()
                .any(|l| matches!(l, DiffLine::Delete(s) if s.contains("HelperA"))),
            "{report:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| matches!(l, DiffLine::Insert(s) if s.contains("HelperB"))),
            "{report:#?}"
        );
    }

    #[test]
    fn duplicate_pack_keys_match_exact_content_before_ordinal() {
        use crate::diff::{diff_swfs, DiffKind, DiffOptions, ScriptChange};
        use crate::export::Kind;
        use crate::tags::{code, Tag};

        let make = |vals: &[u8]| {
            let mut abc = base_abc();
            abc.methods.clear();
            for &v in vals {
                let init = library_method(&mut abc, vec![0x24, v, 0x29, 0x47]);
                abc.scripts.push(Script {
                    init,
                    traits: vec![],
                });
            }
            let mut data = vec![0; 5];
            data.extend(abc.to_bytes());
            crate::Swf::new(
                10,
                Default::default(),
                24.0,
                1,
                vec![Tag::new(code::DO_ABC2, data)],
            )
        };
        let opts = DiffOptions {
            kinds: [DiffKind::Export(Kind::Scripts)].into(),
            ..Default::default()
        };
        // Inserting a new `<script initializer>` in front of two existing ones must report
        // only 1 Added script and 0 Modified shifts.
        let forward = diff_swfs(&make(&[10, 20]), &make(&[99, 10, 20]), &opts).unwrap();
        assert_eq!(forward.scripts.len(), 1, "{forward:#?}");
        assert!(matches!(forward.scripts[0].change, ScriptChange::Added { .. }));

        let reverse = diff_swfs(&make(&[99, 10, 20]), &make(&[10, 20]), &opts).unwrap();
        assert_eq!(reverse.scripts.len(), 1, "{reverse:#?}");
        assert!(matches!(reverse.scripts[0].change, ScriptChange::Removed { .. }));
    }

    #[test]
    fn nested_class_inside_class_traits_expands_members_and_detects_edits() {
        let make = |inner_iface: usize, cyclic: bool| {
            let mut abc = base_abc();
            abc.methods.clear();
            let init = library_method(&mut abc, vec![0x47]);
            let cinit_outer = library_method(&mut abc, vec![0x47]);
            let iinit_outer = library_method(&mut abc, vec![0x47]);
            let cinit_inner = library_method(&mut abc, vec![0x47]);
            let iinit_inner = library_method(&mut abc, vec![0x47]);
            let inner_m = library_method(&mut abc, vec![0x24, 1, 0x48]);

            let mut outer_inst = class_instance(1, iinit_outer);
            outer_inst.traits.push(script_class_trait(2, 1));
            let mut inner_inst = class_instance(2, iinit_inner);
            inner_inst.interfaces.push(inner_iface);
            inner_inst.traits.push(method_trait(3, inner_m));
            if cyclic {
                inner_inst.traits.push(script_class_trait(1, 0));
            }
            abc.instances.extend([outer_inst, inner_inst]);
            abc.classes.extend([
                Class { cinit: cinit_outer, traits: vec![] },
                Class { cinit: cinit_inner, traits: vec![] },
            ]);
            abc.scripts.push(Script {
                init,
                traits: vec![script_class_trait(1, 0)],
            });
            pack(&abc, vec![0])
        };

        let a = make(1, false);
        let b = make(2, false);
        assert!(
            a.units.contains_key(&UnitKey::InstanceInit("HelperB.".into())),
            "nested class iinit must be indexed"
        );
        assert!(
            a.units.values().any(|u| u.name.contains("HelperB.")),
            "nested class methods must be indexed"
        );
        assert_ne!(
            a.structure.get("HelperB.implements"),
            b.structure.get("HelperB.implements"),
            "nested class interface edit must surface in structure"
        );
        // Cycle Inner -> Outer terminates cleanly without infinite recursion.
        let cyc = make(1, true);
        assert!(cyc.units.contains_key(&UnitKey::InstanceInit("HelperB.".into())));
    }

    #[test]
    fn renamed_and_reordered_helper_class_preserves_frame_event_shifts() {
        use crate::diff::{diff_swfs, DiffKind, DiffOptions};
        use crate::export::Kind;
        use crate::tags::{code, Tag};

        let make = |helper_name: &str, frame: u8| {
            let mut abc = Abc::empty();
            let ns = crate::abc::pool::ns(&mut abc, crate::abc::ns_kind::PACKAGE, "");
            let primary_mn = crate::abc::pool::qname(&mut abc, ns, "Primary");
            let helper_mn = crate::abc::pool::qname(&mut abc, ns, helper_name);
            let call_mn = crate::abc::pool::qname(&mut abc, ns, "addFrameScript");
            let handler_mn = crate::abc::pool::qname(&mut abc, ns, "onEnter");

            let init = library_method(&mut abc, vec![0x47]);
            let cinit_p = library_method(&mut abc, vec![0x47]);
            let iinit_p = library_method(&mut abc, vec![0x47]);
            let cinit_h = library_method(&mut abc, vec![0x47]);
            let iinit_h = library_method(
                &mut abc,
                vec![
                    0x5d,
                    call_mn as u8,
                    0x24,
                    frame,
                    0x60,
                    handler_mn as u8,
                    0x4f,
                    call_mn as u8,
                    2,
                    0x47,
                ],
            );
            let on_enter = library_method(&mut abc, vec![0x47]);

            abc.instances.push(class_instance(primary_mn, iinit_p));
            let mut helper = class_instance(helper_mn, iinit_h);
            helper.traits.push(method_trait(handler_mn, on_enter));
            abc.instances.push(helper);
            abc.classes.extend([
                Class { cinit: cinit_p, traits: vec![] },
                Class { cinit: cinit_h, traits: vec![] },
            ]);
            abc.scripts.push(Script {
                init,
                traits: vec![script_class_trait(primary_mn, 0), script_class_trait(helper_mn, 1)],
            });
            let mut data = vec![0; 5];
            data.extend(abc.to_bytes());
            crate::Swf::new(
                10,
                Default::default(),
                24.0,
                1,
                vec![Tag::new(code::DO_ABC2, data)],
            )
        };
        let opts = DiffOptions {
            kinds: [DiffKind::Export(Kind::Scripts)].into(),
            ..Default::default()
        };
        let old = make("HelperOld", 2);
        let new = make("HelperNew", 7);
        let forward = diff_swfs(&old, &new, &opts).unwrap();
        let shifts: Vec<_> = forward
            .scripts
            .iter()
            .flat_map(|s| &s.frame_event_shifts)
            .collect();
        assert_eq!(shifts.len(), 1, "{forward:#?}");
        assert_eq!(shifts[0].class, "HelperOld -> HelperNew");
        assert_eq!(shifts[0].method, "onEnter");
        assert_eq!((shifts[0].old_frame, shifts[0].new_frame), (3, 8));

        let reverse = diff_swfs(&new, &old, &opts).unwrap();
        let rev_shifts: Vec<_> = reverse
            .scripts
            .iter()
            .flat_map(|s| &s.frame_event_shifts)
            .collect();
        assert_eq!(rev_shifts.len(), 1, "{reverse:#?}");
        assert_eq!(rev_shifts[0].class, "HelperNew -> HelperOld");
        assert_eq!((rev_shifts[0].old_frame, rev_shifts[0].new_frame), (8, 3));
    }

    /// Same method bodies with different top-level structure (a class's interfaces or an
    /// orphaned top-level const value) must be distinguishable by `stub_fingerprint` even
    /// though exact units without structure would be identical, and the structure identity
    /// must stay stable across constant-pool ordinal shifts.
    #[test]
    fn stub_fingerprint_distinguishes_same_bodies_with_different_structure() {
        use crate::abc::pool;
        use crate::abc::decomp::script::Pack as DecompPack;

        let make = |const_value: i32, iface: usize, pad_pool: bool| -> Abc {
            let mut abc = base_abc();
            abc.methods.clear();
            let init = library_method(&mut abc, vec![0x47]);
            let cinit = library_method(&mut abc, vec![0x47]);
            let iinit = library_method(&mut abc, vec![0x47]);
            let run = library_method(&mut abc, vec![0x24, 7, 0x48]);
            if pad_pool {
                // Same semantic values, shifted constant-pool ordinals.
                let _ = pool::str_id(&mut abc, "unused-pool-padding");
                let _ = pool::int_id(&mut abc, 424242);
            }
            abc.instances.push(Instance {
                name: 1,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: if iface == 0 { vec![] } else { vec![iface] },
                iinit,
                traits: vec![],
            });
            abc.classes.push(Class {
                cinit,
                traits: vec![method_trait(3, run)],
            });
            let class_trait = Trait {
                name: 1,
                attrs: 0,
                data: TraitData::Class { slot_id: 0, class: 0 },
                metadata: vec![],
            };
            let int_idx = pool::int_id(&mut abc, const_value);
            let orphan_const = Trait {
                name: 3,
                attrs: 0,
                data: TraitData::Const {
                    slot_id: 0,
                    type_name: 0,
                    value: Some(crate::abc::ValueKind { kind: 0x03, index: int_idx }),
                },
                metadata: vec![],
            };
            abc.scripts.push(Script {
                init,
                traits: vec![class_trait, orphan_const],
            });
            abc
        };

        let stub = |traits: Vec<usize>| {
            let abc_id = AbcId {
                input: InputId(0),
                tag_path: vec![0],
                ordinal: 0,
            };
            PackStub {
                id: PackId::new(&abc_id, 0, 0, PassToken::next_pass()),
                abc_ordinal: 0,
                unique_idx: 0,
                script: 0,
                pack_idx: 0,
                traits,
                is_simple: false,
            }
        };
        let state_for = |abc: Abc| -> UniqueAbcState {
            let state = UniqueAbcState::new(Arc::new(abc));
            let claimed_pack = DecompPack {
                script: 0,
                traits: vec![0],
                is_simple: false,
            };
            let _ = state.claimed(&[&claimed_pack]);
            state
        };
        let fingerprint = |state: &UniqueAbcState, stub: &PackStub| {
            let unique = vec![Some(UniqueAbcState::new(Arc::new((*state.abc).clone())))];
            // Re-claim on the clone so the trailing pack sees the same unclaimed const.
            let claimed_pack = DecompPack {
                script: 0,
                traits: vec![0],
                is_simple: false,
            };
            let _ = unique[0].as_ref().unwrap().claimed(&[&claimed_pack]);
            stub_fingerprint(stub, &unique)
        };

        // Two runs with the same structure but shifted pool ordinals stay identical.
        let base = state_for(make(1, 0, false));
        let padded = state_for(make(1, 0, true));
        let base_class = fingerprint(&base, &stub(vec![0]));
        let padded_class = fingerprint(&padded, &stub(vec![0]));
        let base_tail = fingerprint(&base, &stub(vec![]));
        let padded_tail = fingerprint(&padded, &stub(vec![]));
        assert_eq!(base_class.exact, padded_class.exact, "pool ordinals must not affect class pack identity");
        assert_eq!(base_class.units, padded_class.units, "pool ordinals must not affect class pack units");
        assert_eq!(base_tail.exact, padded_tail.exact, "pool ordinals must not affect trailing pack identity");
        assert_eq!(base_tail.units, padded_tail.units, "pool ordinals must not affect trailing pack units");

        // Same bodies, different class structure (interfaces): the class pack must differ
        // even though every method unit is identical.
        let other_iface = state_for(make(1, 1, false));
        let iface_class = fingerprint(&other_iface, &stub(vec![0]));
        assert!(base_class.exact.is_some());
        assert_ne!(base_class.exact, iface_class.exact, "different class structure must change exact identity");
        assert_ne!(base_class.units, iface_class.units, "class structure must participate in unit overlap");

        // Same bodies, different orphaned top-level const value: the trailing pack must
        // differ, and the shared-unit overlap must penalize the mismatched structure so a
        // repeated-body duplicate group cannot cross-pair.
        let other_const = state_for(make(2, 0, false));
        let const_tail = fingerprint(&other_const, &stub(vec![]));
        assert!(base_tail.exact.is_some());
        assert_ne!(base_tail.exact, const_tail.exact, "orphaned const value must change trailing pack identity");
        assert_ne!(base_tail.units, const_tail.units, "trailing pack structure must participate in unit overlap");
        let same_pair = fingerprint_overlap(&base_tail, &base_tail);
        let cross_pair = fingerprint_overlap(&base_tail, &const_tail);
        assert!(
            same_pair.0 > cross_pair.0,
            "same-structure pack must share more units than a different-structure pack: {same_pair:?} vs {cross_pair:?}"
        );
        assert!(same_pair.1 >= cross_pair.1, "same pack cannot share fewer ops");
        assert_eq!(base_class.units.is_empty(), false);
    }
}
