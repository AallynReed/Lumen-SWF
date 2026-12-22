//! Asset pairing.
//!
//! Pairing runs in stages: named assets by symbol, then unnamed assets by payload hash, then
//! by character ID, and finally by a single SymbolClass fallback. Every stage is reported as
//! an [`Outcome`] so the emitted [`AssetDiff`](super::AssetDiff) list is deterministic and
//! mirrors under a swapped old/new pair. Report emission lives in [`super::emit`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rustc_hash::FxHashMap;

use crate::export::Kind;

use super::tag_slots::button_sound_slots;
use super::*;

#[cfg(test)]
thread_local! {
    /// Test-only observation point: number of settled component pairings accumulated so far.
    /// A component must leave its pairs in the shared accumulator for the ones that follow.
    static ACCUMULATED_COMPONENT_PAIRS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MAX_COMPONENT_ROUNDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static GLOBAL_TAIL_ROUNDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A pairing outcome with its report key, assigned before output filters run.
pub(super) struct Paired<'a> {
    pub(super) key: String,
    pub(super) outcome: Outcome<'a>,
}

pub(super) enum Outcome<'a> {
    Pair(Box<AssetEntry<'a>>, Box<AssetEntry<'a>>),
    Removed(Box<AssetEntry<'a>>),
    Added(Box<AssetEntry<'a>>),
}

fn stage_of(entry: &AssetEntry<'_>) -> usize {
    match entry.kind {
        Kind::Images if entry.tag.code == code::GFX_DEFINE_SUB_IMAGE => 1,
        Kind::Images | Kind::Sounds | Kind::BinaryData | Kind::Fonts | Kind::Movies => 0,
        Kind::Shapes | Kind::MorphShapes | Kind::Texts => 2,
        Kind::Buttons => 3,
        Kind::Sprites | Kind::Frames | Kind::Scripts => 4,
    }
}

/// Imports have no local asset tag. Assign an identity even to one-sided imports so
/// changing the URL or name at a fixed id cannot look like a dangling reference.
fn map_imported_symbols(old: &[&Tag], new: &[&Tag], id_map: &mut IdMap) -> u32 {
    use crate::io::Reader;
    use std::sync::Arc;

    let mut symbols = BTreeMap::new();
    for (side, tags) in [(Side::Old, old), (Side::New, new)] {
        for tag in tags {
            let Ok((url, entries)) = crate::diff::tag_meta::meta::import_assets(&mut Reader::new(&tag.body), tag.code) else {
                continue;
            };
            let url = Arc::<str>::from(url);
            for entry in entries {
                symbols.entry((url.clone(), entry.name)).or_insert_with(Vec::new).push((side, entry.id));
            }
        }
    }
    let mut next = 0;
    for targets in symbols.into_values() {
        for (side, id) in targets {
            if id_map.binding_kind(side, id).is_none() {
                id_map.record(side, id, CanonicalId(next));
            }
        }
        next += 1;
    }
    next
}

/// Structural peer colors for unnamed buttons/sprites that belong to a reference cycle
/// (including a self-reference). Acyclic anonymous chains converge through ordinary canonical
/// assignment, but a pure id shift of a cycle has no first pair to bootstrap the map, so only
/// cyclic definitions receive a peer domain. The color combines the reference-free structure,
/// the SCC size, and iterated neighbor colors (with an explicit self-edge marker), so a
/// changed cycle topology cannot silently hash equal to a different graph.
fn cycle_peer_colors(entries: &[&AssetEntry<'_>], version: u8) -> BTreeMap<u16, [u8; 32]> {
    let mut id_to_node: BTreeMap<u16, usize> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(id) = entry.id {
            id_to_node.entry(id).or_insert(index);
        }
    }
    let mut edges: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    for (from, entry) in entries.iter().enumerate() {
        for id in definition_references(entry) {
            if let Some(&to) = id_to_node.get(&id) {
                edges[from].push(to);
            }
        }
    }
    // Iterative Kosaraju: finish order, then reverse-graph DFS in that order marks SCCs.
    let mut seen = vec![false; entries.len()];
    let mut order = Vec::with_capacity(entries.len());
    for start in 0..entries.len() {
        if seen[start] {
            continue;
        }
        seen[start] = true;
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        while let Some((node, next)) = stack.last_mut() {
            if let Some(&to) = edges[*node].get(*next) {
                *next += 1;
                if !seen[to] {
                    seen[to] = true;
                    stack.push((to, 0));
                }
            } else {
                order.push(*node);
                stack.pop();
            }
        }
    }
    let mut reverse: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    for (from, targets) in edges.iter().enumerate() {
        for &to in targets {
            reverse[to].push(from);
        }
    }
    let mut assigned = vec![false; entries.len()];
    let mut colors: Vec<Option<[u8; 32]>> = vec![None; entries.len()];
    for &start in order.iter().rev() {
        if assigned[start] {
            continue;
        }
        let mut component = Vec::new();
        let mut stack = vec![start];
        assigned[start] = true;
        while let Some(node) = stack.pop() {
            component.push(node);
            for &from in &reverse[node] {
                if !assigned[from] {
                    assigned[from] = true;
                    stack.push(from);
                }
            }
        }
        let has_self_loop = component.len() == 1 && edges[component[0]].contains(&component[0]);
        if component.len() == 1 && !has_self_loop {
            continue;
        }
        let component_set: BTreeSet<usize> = component.iter().copied().collect();
        let base: Vec<[u8; 32]> = component
            .iter()
            .map(|&node| {
                let entry = entries[node];
                let structure = match entry.kind {
                    Kind::Sprites => sprite_structure_hash(entry.tag, version),
                    Kind::Buttons => button_structure_hash(entry.tag),
                    _ => [0u8; 32],
                };
                let mut hasher = blake3::Hasher::new();
                hasher.update(&structure);
                hasher.update(&(component.len() as u64).to_le_bytes());
                *hasher.finalize().as_bytes()
            })
            .collect();
        let mut current = base;
        for _ in 0..component.len() {
            let mut next = Vec::with_capacity(component.len());
            for (local, &node) in component.iter().enumerate() {
                let mut hasher = blake3::Hasher::new();
                hasher.update(&current[local]);
                for id in definition_references(entries[node]) {
                    let Some(&to) = id_to_node.get(&id) else {
                        hasher.update(&[0]);
                        continue;
                    };
                    if !component_set.contains(&to) {
                        hasher.update(&[1]);
                        continue;
                    }
                    let target_local = component
                        .iter()
                        .position(|&target| target == to)
                        .expect("component member");
                    hasher.update(&[2]);
                    hasher.update(&[u8::from(to == node)]);
                    hasher.update(&current[target_local]);
                }
                next.push(*hasher.finalize().as_bytes());
            }
            if next == current {
                break;
            }
            current = next;
        }
        for (local, &node) in component.iter().enumerate() {
            colors[node] = Some(current[local]);
        }
    }
    let mut out = BTreeMap::new();
    for (node, color) in colors.into_iter().enumerate() {
        if let (Some(id), Some(color)) = (entries[node].id, color) {
            out.insert(id, color);
        }
    }
    out
}

fn definition_references(entry: &AssetEntry<'_>) -> Vec<u16> {
    let mut refs = Vec::new();
    match entry.kind {
        Kind::Sprites => refs.extend(sprite_references(entry.tag)),
        Kind::Buttons => refs.extend(button_references(entry.tag)),
        _ => {}
    }
    refs.extend(
        entry
            .companions
            .iter()
            .flat_map(|tag| button_sound_slots(tag).unwrap_or_default())
            .map(|(_, id)| id),
    );
    refs
}

/// Pair every indexed asset kind in dependency stages so references resolve even when the
/// target is filtered out.
pub(super) fn pair_assets<'a>(
    mut old: SideIndex<'a>,
    mut new: SideIndex<'a>,
    old_version: u8,
    new_version: u8,
    opts: &DiffOptions,
) -> (IdMap, Vec<Paired<'a>>) {
    let mut id_map = IdMap::default();
    let mut outcomes = Vec::new();
    let mut old_unnamed_by_stage: [Vec<AssetEntry<'a>>; 5] = Default::default();
    for entry in old.unnamed.drain(..) {
        let stage = stage_of(&entry);
        old_unnamed_by_stage[stage].push(entry);
    }
    let mut new_unnamed_by_stage: [Vec<AssetEntry<'a>>; 5] = Default::default();
    for entry in new.unnamed.drain(..) {
        let stage = stage_of(&entry);
        new_unnamed_by_stage[stage].push(entry);
    }

    let named_keys: Vec<(Kind, String)> = old
        .named
        .keys()
        .chain(new.named.keys())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    // Definition existence is a property of the indexed files, not of pairing or report
    // filters: it decides which unpaired references share the placeholder domain. The unnamed
    // buckets were drained above, so read them from their per-stage staging arrays.
    let [old_defs, new_defs] = &mut id_map.defined;
    for (definitions, named, unnamed) in [
        (old_defs, &old.named, &old_unnamed_by_stage),
        (new_defs, &new.named, &new_unnamed_by_stage),
    ] {
        for entry in named.values().chain(unnamed).flatten() {
            if let Some(id) = entry.id {
                definitions.insert(id, entry.kind);
            }
        }
    }
    // Anonymous reference cycles cannot start from a canonical id: every member references
    // another unpaired member, so raw side-specific domains never meet. Seed only cycle
    // members with a reference-free structural digest; unrelated acyclic chains keep the
    // iterative dependency rounds (and their bounded work) unchanged.
    for (side, stage_entries, version) in [
        (Side::Old, &old_unnamed_by_stage, old_version),
        (Side::New, &new_unnamed_by_stage, new_version),
    ] {
        let entries: Vec<&AssetEntry<'a>> = stage_entries[3]
            .iter()
            .chain(&stage_entries[4])
            .collect();
        for (id, digest) in cycle_peer_colors(&entries, version) {
            id_map.record_peer(side, id, digest);
        }
    }
    let mut next_canonical = map_imported_symbols(&old.imports, &new.imports, &mut id_map);
    let stages: Vec<_> = named_keys
        .iter()
        .map(|key| {
            old.named
                .get(key)
                .into_iter()
                .chain(new.named.get(key))
                .flatten()
                .map(stage_of)
                .max()
                .unwrap_or(0)
        })
        .collect();
    for stage in 0..4 {
        // Re-hash composite entries for stages >= 1 using child IDs resolved in earlier stages.
        if stage >= 1 {
            for (key, &bucket_stage) in named_keys.iter().zip(&stages) {
                if bucket_stage == stage {
                    if let Some(entries) = old.named.get_mut(key) {
                        for e in entries {
                            normalize_entry(e, old_version, Side::Old, &id_map);
                        }
                    }
                    if let Some(entries) = new.named.get_mut(key) {
                        for e in entries {
                            normalize_entry(e, new_version, Side::New, &id_map);
                        }
                    }
                }
            }
            for e in &mut old_unnamed_by_stage[stage] {
                normalize_entry(e, old_version, Side::Old, &id_map);
            }
            for e in &mut new_unnamed_by_stage[stage] {
                normalize_entry(e, new_version, Side::New, &id_map);
            }
        }

        let mut stage_pairs: Vec<(AssetEntry<'a>, AssetEntry<'a>)> = Vec::new();
        for (key, &bucket_stage) in named_keys.iter().zip(&stages) {
            if bucket_stage == stage {
                let a = old.named.remove(key).unwrap_or_default();
                let b = new.named.remove(key).unwrap_or_default();
                pair_named(a, b, &mut stage_pairs, &mut outcomes);
            }
        }
        let a_unnamed = std::mem::take(&mut old_unnamed_by_stage[stage]);
        let b_unnamed = std::mem::take(&mut new_unnamed_by_stage[stage]);
        if !a_unnamed.is_empty() || !b_unnamed.is_empty() {
            pair_unnamed(a_unnamed, b_unnamed, &mut stage_pairs, &mut outcomes);
        }
        pair_rekeyed_payloads(&mut outcomes, &mut stage_pairs);
        assign_stage_canonicals(stage_pairs, &mut next_canonical, &mut id_map, &mut outcomes);
    }

    // Sprites nest arbitrarily deep, so a sprite's digest depends on its children's canonical
    // pairing: one pass can pair a nested sprite against the wrong partner and poison every
    // ancestor hash above it. Instead of re-pairing the whole stage round after round, the
    // sprite buckets are ordered by their child-reference graph: acyclic buckets run once in
    // reverse topological order (every child's canonical id is final before the parent
    // normalizes against it), and only buckets inside a reference cycle keep iterating until
    // their pairing set settles or starts to oscillate. The stage 0-3 map and ordinal cursor
    // stay fixed (base_map/base_next); the final back-fill rebuilds canonical assignments from
    // the base so stale intermediate numbering cannot leak.
    let sprite_keys: Vec<(Kind, String)> = named_keys
        .iter()
        .filter(|(kind, _)| *kind == Kind::Sprites)
        .cloned()
        .collect();
    let base_map = id_map.clone();
    let base_next = next_canonical;
    // Bucket graph: one node per named sprite key plus one node for the unnamed sprite pool.
    // A node depends on another when any of its entries places the other's character id on
    // either side; the union across sides keeps the order input-swap-invariant.
    let unnamed_node = sprite_keys.len();
    let graph_nodes = sprite_keys.len() + 1;
    // One round settles one nesting level, because a parent's digest only changes after its
    // child's canonical id is fixed. A component's depth is therefore bounded by the number of
    // its entries, not by the number of its buckets (a whole chain can sit in the one unnamed
    // pool).
    let node_entries: Vec<usize> = (0..graph_nodes)
        .map(|node| {
            if node == unnamed_node {
                old_unnamed_by_stage[4].len() + new_unnamed_by_stage[4].len()
            } else {
                let key = &sprite_keys[node];
                old.named.get(key).map_or(0, Vec::len) + new.named.get(key).map_or(0, Vec::len)
            }
        })
        .collect();
    // Index every sprite definition by its union bucket. A per-side `named` position is not a
    // graph node: after a named sprite is added or deleted the two sides carry different keys,
    // and unrelated named keys share the map, so the position names the wrong bucket (or runs
    // past `graph_nodes`).
    let mut old_id_to_bucket: FxHashMap<u16, usize> = FxHashMap::default();
    let mut new_id_to_bucket: FxHashMap<u16, usize> = FxHashMap::default();
    for (bucket, key) in sprite_keys.iter().enumerate() {
        for entry in old.named.get(key).map_or(&[][..], Vec::as_slice) {
            if let Some(id) = entry.id {
                old_id_to_bucket.entry(id).or_insert(bucket);
            }
        }
        for entry in new.named.get(key).map_or(&[][..], Vec::as_slice) {
            if let Some(id) = entry.id {
                new_id_to_bucket.entry(id).or_insert(bucket);
            }
        }
    }
    // Resolve unnamed ids on the referencing side, even if the other movie reused
    // the same numeric id for a named definition.
    let mut deps: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); graph_nodes];
    for (side, unnamed, mut buckets) in [
        (&old, &old_unnamed_by_stage[4], old_id_to_bucket),
        (&new, &new_unnamed_by_stage[4], new_id_to_bucket),
    ] {
        for id in unnamed.iter().filter_map(|entry| entry.id) {
            buckets.entry(id).or_insert(unnamed_node);
        }
        for (node, edges) in deps.iter_mut().enumerate() {
            let entries = if node == unnamed_node {
                unnamed.as_slice()
            } else {
                side.named
                    .get(&sprite_keys[node])
                    .map_or(&[][..], Vec::as_slice)
            };
            for entry in entries {
                edges.extend(
                    sprite_references(entry.tag)
                        .iter()
                        .filter_map(|id| buckets.get(id).copied()),
                );
            }
        }
    }
    let self_refs: Vec<_> = deps
        .iter()
        .enumerate()
        .map(|(i, edges)| edges.contains(&i))
        .collect();

    // Tarjan strongly connected components over the dependency graph. Components emitted in
    // reverse discovery order are in reverse topological order of dependencies: a component's
    // dependencies are always emitted before the component itself.
    struct Tarjan {
        deps: Vec<BTreeSet<usize>>,
        index: Vec<Option<u32>>,
        low: Vec<u32>,
        stack: Vec<usize>,
        on_stack: Vec<bool>,
        next: u32,
        components: Vec<Vec<usize>>,
    }
    impl Tarjan {
        fn push_component(&mut self, node: usize) {
            let mut component = Vec::new();
            while let Some(top) = self.stack.pop() {
                self.on_stack[top] = false;
                component.push(top);
                if top == node {
                    break;
                }
            }
            self.components.push(component);
        }
        fn connect(&mut self, start: usize) {
            // Explicit DFS call stack so arbitrarily deep named sprite chains never overflow
            // the call stack while preserving Tarjan's exact discovery and SCC emission order.
            let mut frames: Vec<(usize, std::collections::btree_set::IntoIter<usize>)> = Vec::new();
            let push_frame = |tarjan: &mut Self,
                              frames: &mut Vec<(usize, std::collections::btree_set::IntoIter<usize>)>,
                              node: usize| {
                tarjan.index[node] = Some(tarjan.next);
                tarjan.low[node] = tarjan.next;
                tarjan.next += 1;
                tarjan.stack.push(node);
                tarjan.on_stack[node] = true;
                let iter = std::mem::take(&mut tarjan.deps[node]).into_iter();
                frames.push((node, iter));
            };
            push_frame(self, &mut frames, start);
            while let Some((node, mut iter)) = frames.pop() {
                let mut descended = false;
                while let Some(dep) = iter.next() {
                    match self.index[dep] {
                        None => {
                            frames.push((node, iter));
                            push_frame(self, &mut frames, dep);
                            descended = true;
                            break;
                        }
                        Some(dep_index) if self.on_stack[dep] => {
                            self.low[node] = self.low[node].min(dep_index);
                        }
                        _ => {}
                    }
                }
                if !descended {
                    if Some(self.low[node]) == self.index[node] {
                        self.push_component(node);
                    }
                    if let Some(&(parent, _)) = frames.last() {
                        self.low[parent] = self.low[parent].min(self.low[node]);
                    }
                }
            }
        }
    }
    let components = {
        let mut tarjan = Tarjan {
            deps,
            index: vec![None; graph_nodes],
            low: vec![0; graph_nodes],
            stack: Vec::new(),
            on_stack: vec![false; graph_nodes],
            next: 0,
            components: Vec::new(),
        };
        for node in 0..graph_nodes {
            if tarjan.index[node].is_none() {
                tarjan.connect(node);
            }
        }
        tarjan.components
    };

    let pair_buckets = |nodes: &[usize], map: &IdMap| {
        let mut pairs = Vec::new();
        let mut leftovers = Vec::new();
        for &node in nodes {
            let (mut a, mut b) = if node == unnamed_node {
                (
                    old_unnamed_by_stage[4].clone(),
                    new_unnamed_by_stage[4].clone(),
                )
            } else {
                let key = &sprite_keys[node];
                (
                    old.named.get(key).cloned().unwrap_or_default(),
                    new.named.get(key).cloned().unwrap_or_default(),
                )
            };
            for entry in &mut a {
                normalize_entry(entry, old_version, Side::Old, map);
            }
            for entry in &mut b {
                normalize_entry(entry, new_version, Side::New, map);
            }
            if node == unnamed_node {
                pair_unnamed(a, b, &mut pairs, &mut leftovers);
            } else {
                pair_named(a, b, &mut pairs, &mut leftovers);
            }
        }
        (pairs, leftovers)
    };
    let mut all_pairs = Vec::new();
    let mut sprite_outcomes = Vec::new();
    #[cfg(test)]
    MAX_COMPONENT_ROUNDS.with(|count| count.set(0));
    #[cfg(test)]
    GLOBAL_TAIL_ROUNDS.with(|count| count.set(0));
    for component in &components {
        let cyclic = component.len() > 1 || self_refs[component[0]];
        let entries: usize = component.iter().map(|&node| node_entries[node]).sum();
        if entries == 0 {
            continue;
        }
        // Only cycles need a snapshot to remove tentative mappings between rounds.
        let before = cyclic.then(|| id_map.clone());
        let first = next_canonical;
        let mut seen = BTreeSet::new();
        for round in 0..=entries {
            let (mut pairs, leftovers) = pair_buckets(component, &id_map);
            let done = !cyclic || round == entries || !seen.insert(pairing_key(&pairs));
            if round > 0 {
                id_map.clone_from(before.as_ref().unwrap());
                next_canonical = first;
            }
            map_stage_pairs(&mut pairs, &mut next_canonical, &mut id_map);
            if done {
                all_pairs.extend(pairs);
                sprite_outcomes.extend(leftovers);
                #[cfg(test)]
                MAX_COMPONENT_ROUNDS.with(|count| count.set(count.get().max(round + 1)));
                break;
            }
        }
        #[cfg(test)]
        ACCUMULATED_COMPONENT_PAIRS.with(|count| count.set(all_pairs.len()));
    }
    // Only a cross-bucket match can invalidate the settled dependency order.
    let settled = all_pairs.len();
    pair_rekeyed_payloads(&mut sprite_outcomes, &mut all_pairs);
    let repair = all_pairs.len() != settled;
    let mut seen = BTreeSet::new();
    if repair {
        seen.insert(pairing_key(&all_pairs));
    }
    id_map.clone_from(&base_map);
    next_canonical = base_next;
    assign_stage_canonicals(
        all_pairs,
        &mut next_canonical,
        &mut id_map,
        &mut sprite_outcomes,
    );
    if repair {
        let nodes: Vec<_> = (0..graph_nodes).collect();
        for _ in 0..=node_entries.iter().sum::<usize>() {
            #[cfg(test)]
            GLOBAL_TAIL_ROUNDS.with(|count| count.set(count.get() + 1));
            let (mut pairs, mut leftovers) = pair_buckets(&nodes, &id_map);
            pair_rekeyed_payloads(&mut leftovers, &mut pairs);
            let repeated = !seen.insert(pairing_key(&pairs));
            id_map.clone_from(&base_map);
            next_canonical = base_next;
            assign_stage_canonicals(pairs, &mut next_canonical, &mut id_map, &mut leftovers);
            sprite_outcomes = leftovers;
            if repeated {
                break;
            }
        }
    }
    // Buttons are the only stage-3 asset kind whose payload references stage-4 characters:
    // their stage-3 hashes were rewritten while the placed sprites were still unpaired, so a
    // synchronized renumbering of a button and its anonymous sprite reads as one removal plus
    // one addition. The id map is final now; re-decide the button outcomes against it, then
    // re-pair the leftovers whose rewritten payloads match — one symmetric pass, and the
    // re-paired halves get canonicals from the shared cursor without touching stage 0-3
    // assignments (a stage-3 pair's canonicals are already settled and stay recorded).
    let mut button_outcomes = Vec::new();
    let mut other_outcomes = Vec::new();
    for outcome in std::mem::take(&mut outcomes) {
        if outcome.report_entry().kind == Kind::Buttons {
            button_outcomes.push(outcome);
        } else {
            other_outcomes.push(outcome);
        }
    }
    // Buttons and sprites can depend on each other in either direction: a button places a
    // sprite, and a sprite may place a button. Re-pairing one side appends canonical ids that
    // the other side's leftovers need to see, so alternate bounded rekey passes until no new
    // pair is found. Already paired outcomes are passed through untouched, preserving every
    // explicit/canonical assignment made by earlier stages.
    let rekey_button_leftovers = |button_outcomes: &mut Vec<Outcome<'a>>,
                                     id_map: &mut IdMap,
                                     next_canonical: &mut u32|
     -> bool {
        for outcome in button_outcomes.iter_mut() {
            match outcome {
                Outcome::Pair(old, new) => {
                    normalize_entry(old, old_version, Side::Old, id_map);
                    normalize_entry(new, new_version, Side::New, id_map);
                }
                Outcome::Removed(old) => normalize_entry(old, old_version, Side::Old, id_map),
                Outcome::Added(new) => normalize_entry(new, new_version, Side::New, id_map),
            }
        }
        let mut pairs = Vec::new();
        pair_rekeyed_payloads(button_outcomes, &mut pairs);
        let found = !pairs.is_empty();
        assign_stage_canonicals(pairs, next_canonical, id_map, button_outcomes);
        found
    };
    let rekey_sprite_leftovers = |sprite_outcomes: &mut Vec<Outcome<'a>>,
                                     id_map: &mut IdMap,
                                     next_canonical: &mut u32|
     -> bool {
        for outcome in sprite_outcomes.iter_mut() {
            match outcome {
                Outcome::Pair(old, new) => {
                    normalize_entry(old, old_version, Side::Old, id_map);
                    normalize_entry(new, new_version, Side::New, id_map);
                }
                Outcome::Removed(old) => normalize_entry(old, old_version, Side::Old, id_map),
                Outcome::Added(new) => normalize_entry(new, new_version, Side::New, id_map),
            }
        }
        let mut pairs = Vec::new();
        pair_rekeyed_payloads(sprite_outcomes, &mut pairs);
        let found = !pairs.is_empty();
        assign_stage_canonicals(pairs, next_canonical, id_map, sprite_outcomes);
        found
    };
    let mutual_budget = 1
        + outcomes
            .iter()
            .filter(|outcome| outcome.report_entry().kind == Kind::Buttons)
            .count()
        + sprite_outcomes.len();
    if !button_outcomes.is_empty() {
        rekey_button_leftovers(&mut button_outcomes, &mut id_map, &mut next_canonical);
    }
    let mut mutual_progress = true;
    for _ in 0..mutual_budget {
        if !mutual_progress {
            break;
        }
        let sprite_found =
            rekey_sprite_leftovers(&mut sprite_outcomes, &mut id_map, &mut next_canonical);
        let button_found =
            rekey_button_leftovers(&mut button_outcomes, &mut id_map, &mut next_canonical);
        mutual_progress = sprite_found || button_found;
    }
    outcomes = other_outcomes;
    outcomes.append(&mut button_outcomes);

    // Canonical allocation sorts the full pairing set. Re-normalize after the last assignment,
    // including bounded/oscillating exits, so report verdicts and ordinal suppression use the
    // exact same map that emit_assets receives; no emit-interface change is needed.
    for outcome in &mut sprite_outcomes {
        match outcome {
            Outcome::Pair(old, new) => {
                normalize_entry(old, old_version, Side::Old, &id_map);
                normalize_entry(new, new_version, Side::New, &id_map);
            }
            Outcome::Removed(old) => normalize_entry(old, old_version, Side::Old, &id_map),
            Outcome::Added(new) => normalize_entry(new, new_version, Side::New, &id_map),
        }
    }
    outcomes.append(&mut sprite_outcomes);

    // Reserve ordinals for unchanged and filtered entries as well. New-only entries
    // follow the baseline entries, in new walk order. Skip ordinal consumption on
    // suppressed unnamed IdShifted entries so they never perturb Added/Removed keys.
    outcomes.sort_unstable_by_key(Outcome::order_key);
    let mut ordinals = BTreeMap::new();
    let mut used_keys: BTreeSet<(Kind, String)> = BTreeSet::new();
    let paired = outcomes
        .into_iter()
        .map(|outcome| {
            let suppressed_unnamed_shift = match &outcome {
                Outcome::Pair(a, b) => {
                    !opts.show_non_semantic
                        && a.name.is_none()
                        && b.name.is_none()
                        && a.id != b.id
                        && a.hash == b.hash
                }
                _ => false,
            };
            let entry = outcome.report_entry();
            let base = base_key(entry);
            let key = if suppressed_unnamed_shift {
                base
            } else {
                let ordinal = ordinals.entry((entry.kind, base.clone())).or_insert(0);
                loop {
                    *ordinal += 1;
                    let candidate = if *ordinal == 1 {
                        base.clone()
                    } else {
                        format!("{base} #{}", *ordinal)
                    };
                    if used_keys.insert((entry.kind, candidate.clone())) {
                        break candidate;
                    }
                }
            };
            Paired { key, outcome }
        })
        .collect();
    (id_map, paired)
}

// Keep only a fixed-size signature per round, even for a long unnamed chain.
fn pairing_key(pairs: &[(AssetEntry<'_>, AssetEntry<'_>)]) -> [u8; 32] {
    let mut key = pairs
        .iter()
        .map(|(a, b)| (a.order, b.order))
        .collect::<Vec<_>>();
    key.sort_unstable();
    let mut hash = blake3::Hasher::new();
    for (old, new) in key {
        hash.update(&old.to_le_bytes());
        hash.update(&new.to_le_bytes());
    }
    *hash.finalize().as_bytes()
}

/// Symmetric pair ordering key. Uses only round-stable fields (name, original file id, walk
/// order): the normalized digest changes between fixpoint rounds, and folding it in would
/// churn the canonical numbering forever.
pub(super) fn entry_sym_key<'b>(
    e: &'b AssetEntry<'_>,
) -> (Kind, Option<&'b str>, Option<u16>, usize) {
    (e.kind, e.name.as_deref(), e.id, e.order)
}

/// Assigns `CanonicalId`s symmetrically from unordered pair keys so `diff(A, B)` and `diff(B, A)`
/// compute identical canonical hashes and AS2 sprite keys.
pub(super) fn assign_stage_canonicals<'a>(
    mut stage_pairs: Vec<(AssetEntry<'a>, AssetEntry<'a>)>,
    next_canonical: &mut u32,
    id_map: &mut IdMap,
    outcomes: &mut Vec<Outcome<'a>>,
) {
    map_stage_pairs(&mut stage_pairs, next_canonical, id_map);
    outcomes.extend(
        stage_pairs
            .into_iter()
            .map(|(a, b)| Outcome::Pair(Box::new(a), Box::new(b))),
    );
}

fn map_stage_pairs(
    stage_pairs: &mut [(AssetEntry<'_>, AssetEntry<'_>)],
    next_canonical: &mut u32,
    id_map: &mut IdMap,
) {
    stage_pairs.sort_unstable_by(|(a1, b1), (a2, b2)| {
        let k1 = {
            let (ka, kb) = (entry_sym_key(a1), entry_sym_key(b1));
            if ka <= kb {
                (ka, kb)
            } else {
                (kb, ka)
            }
        };
        let k2 = {
            let (ka, kb) = (entry_sym_key(a2), entry_sym_key(b2));
            if ka <= kb {
                (ka, kb)
            } else {
                (kb, ka)
            }
        };
        k1.cmp(&k2)
    });
    for (old, new) in stage_pairs {
        let canonical = CanonicalId(*next_canonical);
        *next_canonical += 1;
        if let Some(id) = old.id {
            id_map.record(Side::Old, id, canonical);
        }
        if let Some(id) = new.id {
            id_map.record(Side::New, id, canonical);
        }
    }
}

pub(super) fn record_pair<'a>(
    stage_pairs: &mut Vec<(AssetEntry<'a>, AssetEntry<'a>)>,
    old: AssetEntry<'a>,
    new: AssetEntry<'a>,
) {
    stage_pairs.push((old, new));
}

pub(super) fn pair_named<'a>(
    mut old: Vec<AssetEntry<'a>>,
    mut new: Vec<AssetEntry<'a>>,
    stage_pairs: &mut Vec<(AssetEntry<'a>, AssetEntry<'a>)>,
    paired: &mut Vec<Outcome<'a>>,
) {
    sort_entries(&mut old);
    sort_entries(&mut new);

    // Same id first (O(N + M) two-pointer merge on sorted entries): an edited asset keeps its
    // identity even when its payload changed.
    let mut old_left = Vec::new();
    let mut new_mid = Vec::new();
    let mut old_it = old.into_iter().peekable();
    let mut new_it = new.into_iter().peekable();
    while let (Some(a), Some(b)) = (old_it.peek(), new_it.peek()) {
        if a.id.is_some() && a.id == b.id {
            let a = old_it.next().unwrap();
            let b = new_it.next().unwrap();
            record_pair(stage_pairs, a, b);
        } else if a.id <= b.id {
            old_left.push(old_it.next().unwrap());
        } else {
            new_mid.push(new_it.next().unwrap());
        }
    }
    old_left.extend(old_it);
    new_mid.extend(new_it);

    // Then byte-identical payloads whose id moved: a non-semantic id shift.
    let mut new_by_hash: BTreeMap<String, VecDeque<usize>> = BTreeMap::new();
    let mut new_slots: Vec<Option<AssetEntry<'a>>> = Vec::with_capacity(new_mid.len());
    for (idx, entry) in new_mid.into_iter().enumerate() {
        new_by_hash
            .entry(entry.hash.clone())
            .or_default()
            .push_back(idx);
        new_slots.push(Some(entry));
    }
    let mut old_rest = Vec::new();
    for entry in old_left {
        if let Some(queue) = new_by_hash.get_mut(&entry.hash) {
            if let Some(idx) = queue.pop_front() {
                let other = new_slots[idx].take().unwrap();
                record_pair(stage_pairs, entry, other);
                continue;
            }
        }
        old_rest.push(entry);
    }

    // Duplicate names with neither the id nor the bytes lining up: pair by stable order.
    let mut new_rest: VecDeque<AssetEntry<'a>> = new_slots.into_iter().flatten().collect();
    for entry in old_rest {
        if let Some(other) = new_rest.pop_front() {
            record_pair(stage_pairs, entry, other);
        } else {
            paired.push(Outcome::Removed(Box::new(entry)));
        }
    }
    for entry in new_rest {
        paired.push(Outcome::Added(Box::new(entry)));
    }
}

pub(super) fn pair_unnamed<'a>(
    old: Vec<AssetEntry<'a>>,
    new: Vec<AssetEntry<'a>>,
    stage_pairs: &mut Vec<(AssetEntry<'a>, AssetEntry<'a>)>,
    paired: &mut Vec<Outcome<'a>>,
) {
    let mut old_hash: BTreeMap<(Kind, String), Vec<_>> = BTreeMap::new();
    let mut new_hash: BTreeMap<(Kind, String), Vec<_>> = BTreeMap::new();
    for entry in old {
        old_hash
            .entry((entry.kind, entry.hash.clone()))
            .or_default()
            .push(entry);
    }
    for entry in new {
        new_hash
            .entry((entry.kind, entry.hash.clone()))
            .or_default()
            .push(entry);
    }
    let hash_keys: BTreeSet<(Kind, String)> =
        old_hash.keys().chain(new_hash.keys()).cloned().collect();
    let (mut old_left, mut new_left) = (Vec::new(), Vec::new());

    // Phase 1: identical character-id-stripped payloads, regardless of id.
    for key in hash_keys {
        let mut a = old_hash.remove(&key).unwrap_or_default();
        let mut b = new_hash.remove(&key).unwrap_or_default();
        sort_entries(&mut a);
        sort_entries(&mut b);
        let mut a_left = Vec::new();
        let mut b_rest = VecDeque::new();
        let mut a_it = a.into_iter().peekable();
        let mut b_it = b.into_iter().peekable();
        // Prefer staying on the same id before pairing a duplicate by walk order.
        while let (Some(ae), Some(be)) = (a_it.peek(), b_it.peek()) {
            if ae.id.is_some() && ae.id == be.id {
                let ae = a_it.next().unwrap();
                let be = b_it.next().unwrap();
                record_pair(stage_pairs, ae, be);
            } else if ae.id <= be.id {
                a_left.push(a_it.next().unwrap());
            } else {
                b_rest.push_back(b_it.next().unwrap());
            }
        }
        a_left.extend(a_it);
        b_rest.extend(b_it);

        for entry in a_left {
            if let Some(other) = b_rest.pop_front() {
                record_pair(stage_pairs, entry, other);
            } else {
                old_left.push(entry);
            }
        }
        new_left.extend(b_rest);
    }

    // Phase 2: remaining assets with the same (Kind, id) are edits with differing payloads.
    let mut old_id: BTreeMap<(Kind, Option<u16>), Vec<_>> = BTreeMap::new();
    let mut new_id: BTreeMap<(Kind, Option<u16>), Vec<_>> = BTreeMap::new();
    for entry in old_left {
        old_id
            .entry((entry.kind, entry.id))
            .or_default()
            .push(entry);
    }
    for entry in new_left {
        new_id
            .entry((entry.kind, entry.id))
            .or_default()
            .push(entry);
    }
    let id_keys: BTreeSet<(Kind, Option<u16>)> =
        old_id.keys().chain(new_id.keys()).copied().collect();
    for key in id_keys {
        let mut a = old_id.remove(&key).unwrap_or_default();
        let mut b = new_id.remove(&key).unwrap_or_default();
        a.sort_by_key(|entry| entry.order);
        b.sort_by_key(|entry| entry.order);
        let mut b = VecDeque::from(b);
        for entry in a {
            if let Some(other) = b.pop_front() {
                record_pair(stage_pairs, entry, other);
            } else {
                paired.push(Outcome::Removed(Box::new(entry)));
            }
        }
        for entry in b {
            paired.push(Outcome::Added(Box::new(entry)));
        }
    }
}

/// Re-pairs the leftovers that no same-name, same-id or same-payload stage claimed but whose
/// payloads are byte identical: an asset that was anonymous on one side and carries a
/// symbol/export name on the other. Operates on the `Outcome::Removed` / `Outcome::Added`
/// halves `pair_named` and `pair_unnamed` produced, before `assign_stage_canonicals`, so both
/// halves of a match receive one `CanonicalId` and every composite referencing the asset hashes
/// the same on both sides (otherwise a purely renamed child would turn each of its parents
/// into a false `Modified`).
///
/// Leftovers are grouped by whether they carry a name, and only the groups that can be one
/// renamed asset meet: `old_named <-> new_unnamed`, `old_unnamed <-> new_named`, and
/// `old_unnamed <-> new_unnamed`. A named leftover only exists on one side (the same-name
/// stage already consumed both sides), so a `named <-> named` match between two *different*
/// names would be two distinct substitutions, not a rename; pairing it blind also consumed the
/// cross-boundary partner that an anonymous entry sorted behind it still needed.
///
/// Symmetric and deterministic: buckets are keyed by `(Kind, digest)`, so differently sized or
/// differently hashed assets can never meet; within a group entries are matched front-to-front
/// in `(id, walk order)` order, preferring an equal character id first, exactly like
/// `pair_unnamed`. Swapping the two inputs only swaps which half of a match is the old one.
pub(super) fn pair_rekeyed_payloads<'a>(
    outcomes: &mut Vec<Outcome<'a>>,
    stage_pairs: &mut Vec<(AssetEntry<'a>, AssetEntry<'a>)>,
) {
    let mut old_left: Vec<AssetEntry<'a>> = Vec::new();
    let mut new_left: Vec<AssetEntry<'a>> = Vec::new();
    for outcome in std::mem::take(outcomes) {
        match outcome {
            Outcome::Removed(entry) => old_left.push(*entry),
            Outcome::Added(entry) => new_left.push(*entry),
            paired => outcomes.push(paired),
        }
    }
    if old_left.is_empty() || new_left.is_empty() {
        outcomes.extend(
            old_left
                .into_iter()
                .map(|entry| Outcome::Removed(Box::new(entry))),
        );
        outcomes.extend(
            new_left
                .into_iter()
                .map(|entry| Outcome::Added(Box::new(entry))),
        );
        return;
    }

    let mut old_hash: BTreeMap<(Kind, String), Vec<AssetEntry<'a>>> = BTreeMap::new();
    for entry in old_left {
        old_hash
            .entry((entry.kind, entry.hash.clone()))
            .or_default()
            .push(entry);
    }
    let mut new_hash: BTreeMap<(Kind, String), Vec<AssetEntry<'a>>> = BTreeMap::new();
    for entry in new_left {
        new_hash
            .entry((entry.kind, entry.hash.clone()))
            .or_default()
            .push(entry);
    }
    let hash_keys: BTreeSet<(Kind, String)> =
        old_hash.keys().chain(new_hash.keys()).cloned().collect();
    for key in hash_keys {
        let mut a = old_hash.remove(&key).unwrap_or_default();
        let mut b = new_hash.remove(&key).unwrap_or_default();
        sort_entries(&mut a);
        sort_entries(&mut b);
        // Split each side by whether it carries a name; only the groups that can be one renamed
        // asset meet. The order is fixed so the result does not depend on which side is old.
        let mut a_named = Vec::new();
        let mut a_unnamed = Vec::new();
        for entry in a {
            match entry.name {
                Some(_) => a_named.push(entry),
                None => a_unnamed.push(entry),
            }
        }
        let mut b_named = Vec::new();
        let mut b_unnamed = Vec::new();
        for entry in b {
            match entry.name {
                Some(_) => b_named.push(entry),
                None => b_unnamed.push(entry),
            }
        }
        pair_leftovers(&mut a_named, &mut b_unnamed, stage_pairs);
        pair_leftovers(&mut a_unnamed, &mut b_named, stage_pairs);
        pair_leftovers(&mut a_unnamed, &mut b_unnamed, stage_pairs);

        // Anything no allowed group pair claimed stays one-sided.
        for left in a_named.into_iter().chain(a_unnamed) {
            outcomes.push(Outcome::Removed(Box::new(left)));
        }
        for right in b_named.into_iter().chain(b_unnamed) {
            outcomes.push(Outcome::Added(Box::new(right)));
        }
    }
}

/// Pairs the entries of two naming groups that may form one renamed asset: an equal character
/// id first, then front-to-front in the sorted `(id, walk order)` order. Matched entries are
/// removed from both vectors, so the callers can report whatever stays one-sided. The
/// front-to-front step pairs index `i` with index `i` on both sides, which is what keeps a
/// swapped old/new pair mirrored.
fn pair_leftovers<'a>(
    a: &mut Vec<AssetEntry<'a>>,
    b: &mut Vec<AssetEntry<'a>>,
    stage_pairs: &mut Vec<(AssetEntry<'a>, AssetEntry<'a>)>,
) {
    if a.is_empty() || b.is_empty() {
        return;
    }
    // A rename that kept the character id is the common case (a SymbolClass/ExportAssets
    // entry added to an already placed character), so an equal-id partner must not lose to
    // walk order while it is still available.
    let mut a_keep = Vec::with_capacity(a.len());
    let mut b_keep = Vec::with_capacity(b.len());
    let mut a_it = std::mem::take(a).into_iter().peekable();
    let mut b_it = std::mem::take(b).into_iter().peekable();
    while let (Some(old), Some(new)) = (a_it.peek(), b_it.peek()) {
        if old.id.is_some() && old.id == new.id {
            record_pair(stage_pairs, a_it.next().unwrap(), b_it.next().unwrap());
        } else if (old.id, old.order) <= (new.id, new.order) {
            a_keep.push(a_it.next().unwrap());
        } else {
            b_keep.push(b_it.next().unwrap());
        }
    }
    a_keep.extend(a_it);
    b_keep.extend(b_it);
    *a = a_keep;
    *b = b_keep;

    let take = a.len().min(b.len());
    let a_rest = a.split_off(take);
    let b_rest = b.split_off(take);
    let a_front = std::mem::replace(a, a_rest);
    let b_front = std::mem::replace(b, b_rest);
    for (old, new) in a_front.into_iter().zip(b_front) {
        record_pair(stage_pairs, old, new);
    }
}

pub(super) fn normalize_entry(entry: &mut AssetEntry<'_>, version: u8, side: Side, id_map: &IdMap) {
    let hash = match entry.kind {
        Kind::Sprites => {
            let has_refs = entry.tag.sprite.as_ref().is_some_and(|timeline| {
                timeline.tags.iter().any(|tag| timeline_reference(tag.code))
            });
            if !has_refs && entry.companions.is_empty() {
                return;
            }
            sprite_hash(entry.tag, version, Some((side, id_map)))
        }
        Kind::Buttons => button_hash(entry.tag, Some((side, id_map))),
        Kind::Images if entry.tag.code == code::GFX_DEFINE_SUB_IMAGE => {
            content_hash(entry.tag, None, &[], Some((side, id_map)), None)
        }
        Kind::Shapes | Kind::MorphShapes | Kind::Texts => content_hash(
            entry.tag,
            entry.jpeg_tables,
            &entry.video_frames,
            Some((side, id_map)),
            None,
        ),
        _ => return,
    };
    (entry.hash, entry.bytes) = hash_with_companions(hash, &entry.companions, Some((side, id_map)));
}
pub(super) fn sort_entries(entries: &mut [AssetEntry<'_>]) {
    entries.sort_by_key(|entry| (entry.id, entry.order));
}

/// The character ids a sprite timeline places, in timeline order. The same extraction the
/// reference rewrite uses, minus the id-map resolution: the dependency graph is a property of
/// the tag bytes.
fn sprite_references(tag: &Tag) -> Vec<u16> {
    let Some(timeline) = &tag.sprite else {
        return Vec::new();
    };
    timeline
        .tags
        .iter()
        .filter(|tag| timeline_reference(tag.code))
        .filter_map(|tag| {
            if leading_reference(tag.code) {
                let id = u16::from_le_bytes(tag.body.get(..2)?.try_into().ok()?);
                Some(id)
            } else {
                place_reference(tag).map(|(_, _, id)| id)
            }
        })
        .collect()
}

pub(super) fn base_key(entry: &AssetEntry<'_>) -> String {
    entry.name.clone().unwrap_or_else(|| match entry.id {
        Some(id) => format!("{}:{}", entry.kind.dir(), id),
        None => format!("{}:root", entry.kind.dir()),
    })
}

impl<'a> Outcome<'a> {
    fn order_key(&self) -> (Kind, usize, usize) {
        match self {
            Self::Pair(old, new) => (old.kind, old.order, new.order),
            Self::Removed(old) => (old.kind, old.order, usize::MAX),
            Self::Added(new) => (new.kind, usize::MAX, new.order),
        }
    }

    pub(super) fn report_entry(&self) -> &AssetEntry<'a> {
        match self {
            Self::Pair(_, new) | Self::Added(new) => new,
            Self::Removed(old) => old,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::index::{AssetEntry, Side, SideIndex};
    use crate::diff::DiffOptions;
    use crate::export::Kind;
    use crate::tags::{code, Tag, Timeline};
    use std::time::Duration;

    fn serialize(tag: &Tag) -> Vec<u8> {
        let mut out = Vec::new();
        let len = tag.body.len();
        let short_len = u16::try_from(len).expect("test tag fits in a SWF short header");
        if tag.long_header || short_len >= 0x3f {
            out.extend(((tag.code << 6) | 0x3f).to_le_bytes());
            let long_len = u32::try_from(len).expect("test tag fits in a SWF long header");
            out.extend(long_len.to_le_bytes());
        } else {
            out.extend(((tag.code << 6) | short_len).to_le_bytes());
        }
        out.extend_from_slice(&tag.body);
        out
    }

    fn place(id: u16) -> Tag {
        let mut body = vec![0x02];
        body.extend(1u16.to_le_bytes());
        body.extend(id.to_le_bytes());
        Tag::new(code::PLACE_OBJECT2, body)
    }

    fn sprite_tag(id: u16, children: &[u16]) -> Tag {
        let tags: Vec<Tag> = children.iter().copied().map(place).collect();
        let mut body = id.to_le_bytes().to_vec();
        body.extend(1u16.to_le_bytes());
        for child in &tags {
            body.extend(serialize(child));
        }
        let mut tag = Tag::new(code::DEFINE_SPRITE, body);
        tag.sprite = Some(Timeline {
            tags,
            trailer: Vec::new(),
            has_end: true,
        });
        tag
    }

    fn sprite_entry(id: u16, name: &str, children: &[u16], order: usize) -> AssetEntry<'static> {
        let tag = leak(sprite_tag(id, children));
        let (hash, bytes) = sprite_hash(tag, 10, None);
        let mut entry = entry(tag, Kind::Sprites, id, name, &hash, order);
        entry.bytes = bytes;
        entry
    }

    fn named_sprite_entry(name: &str, id: u16, child: u16, order: usize) -> AssetEntry<'static> {
        sprite_entry(id, name, &[child], order)
    }

    fn unnamed_sprite_entry(id: u16, children: &[u16], order: usize) -> AssetEntry<'static> {
        let mut entry = sprite_entry(id, "", children, order);
        entry.name = None;
        entry
    }

    fn leaf_sprite_entry(id: u16, name: Option<&str>, order: usize) -> AssetEntry<'static> {
        let mut entry = sprite_entry(id, name.unwrap_or(""), &[], order);
        entry.name = name.map(str::to_owned);
        entry
    }

    fn leak(tag: Tag) -> &'static Tag {
        Box::leak(Box::new(tag))
    }

    fn entry(
        tag: &'static Tag,
        kind: Kind,
        id: u16,
        name: &str,
        hash: &str,
        order: usize,
    ) -> AssetEntry<'static> {
        AssetEntry {
            kind,
            id: Some(id),
            name: Some(name.to_owned()),
            hash: hash.to_owned(),
            bytes: 0,
            tag,
            path: Vec::new(),
            companions: Vec::new(),
            jpeg_tables: None,
            video_frames: Vec::new(),
            order,
        }
    }

    /// Bucket nodes must be indexed in the union `sprite_keys` order on both sides. The old
    /// `named` position depended on whatever other named keys were still in the map, and the
    /// two sides can differ after a sprite is added or deleted, so cross-bucket edges landed
    /// on the wrong node or past the graph.
    #[test]
    fn added_and_deleted_named_sprites_keep_union_bucket_indices() {
        // Stage-4 named keys are not removed by the 0..=2 pairing stages. Three of them sort
        // before `Kind::Sprites`, so the old position-based lookup runs past `graph_nodes`.
        let frames_a = leak(Tag::new(code::FRAME_LABEL, vec![b'a']));
        let frames_b = leak(Tag::new(code::FRAME_LABEL, vec![b'b']));
        let frames_c = leak(Tag::new(code::FRAME_LABEL, vec![b'c']));
        let deleted = sprite_entry(11, "deleted", &[11], 3);
        let shared_old = sprite_entry(10, "shared", &[11], 4);
        // New side: "deleted" is gone, "added" appears; the shared sprite now references the
        // added bucket's id, a cross-bucket edge that only the union index can spell.
        let added_tag = leak(Tag::new(code::DEFINE_SPRITE, vec![12, 0, 1, 0, 0]));
        let added = entry(added_tag, Kind::Sprites, 12, "added", "added", 0);
        let shared_new = sprite_entry(10, "shared", &[12], 1);

        let mut old = SideIndex::default();
        old.named.insert(
            (Kind::Frames, "root-a".to_owned()),
            vec![entry(frames_a, Kind::Frames, 100, "root-a", "frames", 0)],
        );
        old.named.insert(
            (Kind::Frames, "root-b".to_owned()),
            vec![entry(frames_b, Kind::Frames, 101, "root-b", "frames", 1)],
        );
        old.named.insert(
            (Kind::Frames, "root-c".to_owned()),
            vec![entry(frames_c, Kind::Frames, 102, "root-c", "frames", 2)],
        );
        old.named
            .insert((Kind::Sprites, "deleted".to_owned()), vec![deleted]);
        old.named
            .insert((Kind::Sprites, "shared".to_owned()), vec![shared_old]);

        let mut new = SideIndex::default();
        new.named
            .insert((Kind::Sprites, "added".to_owned()), vec![added]);
        new.named
            .insert((Kind::Sprites, "shared".to_owned()), vec![shared_new]);

        let (id_map, paired) = pair_assets(old, new, 10, 10, &DiffOptions::default());
        let mut pairs = Vec::new();
        let mut removed = Vec::new();
        let mut added_ids = Vec::new();
        for outcome in paired {
            match outcome.outcome {
                Outcome::Pair(a, b) if a.kind == Kind::Sprites => {
                    pairs.push((a.id.unwrap(), b.id.unwrap()));
                }
                Outcome::Removed(e) if e.kind == Kind::Sprites => removed.push(e.id.unwrap()),
                Outcome::Added(e) if e.kind == Kind::Sprites => added_ids.push(e.id.unwrap()),
                _ => {}
            }
        }
        assert_eq!(pairs, vec![(10, 10)]);
        assert_eq!(removed, vec![11]);
        assert_eq!(added_ids, vec![12]);
        assert_eq!(GLOBAL_TAIL_ROUNDS.with(|count| count.get()), 0);
        assert_eq!(id_map.get(Side::Old, 10), id_map.get(Side::New, 10));
        assert!(id_map.get(Side::Old, 10).is_some());
    }

    /// Two self-referential sprite buckets on each side form a pairing 2-cycle: every round
    /// swaps the match. The full history must terminate on the first repeated state and keep
    /// that state's map and pairings instead of sweeping the whole graph once more.
    #[test]
    fn oscillating_sprite_pairings_terminate_deterministically() {
        let o1 = leak(sprite_tag(10, &[11]));
        let o2 = leak(sprite_tag(11, &[10]));
        let n1 = leak(sprite_tag(20, &[20]));
        let n2 = leak(sprite_tag(21, &[21]));

        let mut old = SideIndex::default();
        old.named.insert(
            (Kind::Sprites, "X".to_owned()),
            vec![
                entry(o1, Kind::Sprites, 10, "X", "", 0),
                entry(o2, Kind::Sprites, 11, "X", "", 1),
            ],
        );
        let mut new = SideIndex::default();
        new.named.insert(
            (Kind::Sprites, "X".to_owned()),
            vec![
                entry(n1, Kind::Sprites, 20, "X", "", 0),
                entry(n2, Kind::Sprites, 21, "X", "", 1),
            ],
        );

        let (tx, rx) = std::sync::mpsc::channel();
        // Detached on timeout: the send can never arrive, but the assertion below still fails
        // the test instead of hanging the harness.
        let _worker = std::thread::spawn(move || {
            let result = pair_assets(old, new, 10, 10, &DiffOptions::default());
            let _ = tx.send(result);
        });
        let (id_map, paired) = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result,
            Err(_) => panic!("pair_assets did not terminate within 5s on a 2-cycle of pairings"),
        };

        let mut pairs = Vec::new();
        for outcome in paired {
            match outcome.outcome {
                Outcome::Pair(a, b) => pairs.push((a.id.unwrap(), b.id.unwrap())),
                _ => panic!("expected only paired sprites"),
            }
        }
        pairs.sort_unstable();
        assert_eq!(pairs, vec![(10, 20), (11, 21)]);
        for (old_id, new_id) in pairs {
            let canonical = id_map.get(Side::Old, old_id);
            assert!(canonical.is_some());
            assert_eq!(canonical, id_map.get(Side::New, new_id));
        }
    }

    /// A settled component's canonical ids must stay in the shared map and its pairs in the
    /// shared accumulator; the next component normalizes against them. Two components
    /// (`parent` -> `child`) yield two accumulated pairings.
    #[test]
    fn settled_components_accumulate_pairs_and_canonicals() {
        ACCUMULATED_COMPONENT_PAIRS.with(|count| count.set(0));
        let child = leak(sprite_tag(20, &[]));
        let parent = leak(sprite_tag(21, &[20]));

        let mut old = SideIndex::default();
        old.named.insert(
            (Kind::Sprites, "child".to_owned()),
            vec![entry(child, Kind::Sprites, 20, "child", "", 0)],
        );
        old.named.insert(
            (Kind::Sprites, "parent".to_owned()),
            vec![entry(parent, Kind::Sprites, 21, "parent", "", 1)],
        );
        let mut new = SideIndex::default();
        new.named.insert(
            (Kind::Sprites, "child".to_owned()),
            vec![entry(child, Kind::Sprites, 20, "child", "", 0)],
        );
        new.named.insert(
            (Kind::Sprites, "parent".to_owned()),
            vec![entry(parent, Kind::Sprites, 21, "parent", "", 1)],
        );

        let (id_map, paired) = pair_assets(old, new, 10, 10, &DiffOptions::default());

        assert_eq!(ACCUMULATED_COMPONENT_PAIRS.with(|count| count.get()), 2);
        assert_eq!(paired.len(), 2);
        for outcome in paired {
            match outcome.outcome {
                Outcome::Pair(a, b) => {
                    assert_eq!(a.id, b.id);
                    let canonical: Option<_> = id_map.get(Side::Old, a.id.unwrap());
                    assert!(canonical.is_some());
                    assert_eq!(canonical, id_map.get(Side::New, b.id.unwrap()));
                }
                _ => panic!("expected both components to pair"),
            }
        }
        assert_ne!(
            id_map.get(Side::Old, 20),
            id_map.get(Side::Old, 21),
            "each component pairing needs its own canonical id"
        );
    }

    fn paired_summary(paired: &[Paired<'static>]) -> String {
        paired
            .iter()
            .map(|item| match &item.outcome {
                Outcome::Pair(a, b) => format!("pair({:?}->{:?})", a.id, b.id),
                Outcome::Removed(a) => format!("removed({:?})", a.id),
                Outcome::Added(b) => format!("added({:?})", b.id),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn assert_final_hashes(id_map: &IdMap, paired: &[Paired<'static>]) {
        for item in paired {
            if let Outcome::Pair(old, new) = &item.outcome {
                let mut old = old.clone();
                let mut new = new.clone();
                normalize_entry(&mut old, 10, Side::Old, id_map);
                normalize_entry(&mut new, 10, Side::New, id_map);
                assert_eq!(
                    old.hash, new.hash,
                    "pair {} must match the final IdMap",
                    item.key
                );
            }
        }
    }

    #[test]
    fn named_mixed_component_converges_without_global_repair() {
        // All three buckets form one SCC: A -> unnamed, unnamed -> B, B -> unnamed.
        // A/B receive canonical ids in round zero. Only the next round can resolve the unnamed
        // Sprite through those ids; a third round observes the repeated complete pairing.
        let mut old = SideIndex::default();
        old.named.insert(
            (Kind::Sprites, "a".into()),
            vec![named_sprite_entry("a", 10, 20, 0)],
        );
        old.named.insert(
            (Kind::Sprites, "b".into()),
            vec![named_sprite_entry("b", 11, 20, 1)],
        );
        old.unnamed.push(unnamed_sprite_entry(20, &[11], 2));
        let mut new = SideIndex::default();
        new.named.insert(
            (Kind::Sprites, "a".into()),
            vec![named_sprite_entry("a", 40, 60, 0)],
        );
        new.named.insert(
            (Kind::Sprites, "b".into()),
            vec![named_sprite_entry("b", 41, 60, 1)],
        );
        new.unnamed.push(unnamed_sprite_entry(60, &[41], 2));
        let (id_map, paired) = pair_assets(old, new, 10, 10, &DiffOptions::default());
        assert_eq!(MAX_COMPONENT_ROUNDS.with(|count| count.get()), 3);
        assert_eq!(GLOBAL_TAIL_ROUNDS.with(|count| count.get()), 0);
        assert_eq!(paired.len(), 3);
        for (old_id, new_id) in [(10, 40), (11, 41), (20, 60)] {
            assert!(id_map.get(Side::Old, old_id).is_some());
            assert_eq!(id_map.get(Side::Old, old_id), id_map.get(Side::New, new_id));
        }
        assert_final_hashes(&id_map, &paired);
    }

    #[test]
    fn cross_bucket_rekey_reruns_dependent_sprite_hashes() {
        // New names the old anonymous leaf. DAG components have no reason to revisit the named
        // parent on their own; the global rekey result must actually feed the repair pass.
        let mut old = SideIndex::default();
        old.unnamed.push(leaf_sprite_entry(20, None, 0));
        old.named.insert(
            (Kind::Sprites, "parent".into()),
            vec![named_sprite_entry("parent", 10, 20, 1)],
        );
        let mut new = SideIndex::default();
        new.named.insert(
            (Kind::Sprites, "child".into()),
            vec![leaf_sprite_entry(200, Some("child"), 0)],
        );
        new.named.insert(
            (Kind::Sprites, "parent".into()),
            vec![named_sprite_entry("parent", 100, 200, 1)],
        );
        let (id_map, paired) = pair_assets(old, new, 10, 10, &DiffOptions::default());
        assert_eq!(paired.len(), 2);
        assert_eq!(GLOBAL_TAIL_ROUNDS.with(|count| count.get()), 1);
        assert!(paired
            .iter()
            .all(|item| matches!(item.outcome, Outcome::Pair(..))));
        assert_eq!(id_map.get(Side::Old, 20), id_map.get(Side::New, 200));
        assert!(id_map.get(Side::Old, 20).is_some());
        assert_final_hashes(&id_map, &paired);
    }

    #[test]
    fn unnamed_chain_deeper_than_sixty_four_rounds_converges() {
        let make = |base: u16| {
            let mut side = SideIndex::default();
            for index in (0..80).rev() {
                let id = base + index;
                side.unnamed
                    .push(unnamed_sprite_entry(id, &[id + 1], usize::from(79 - index)));
            }
            side.unnamed.push(leaf_sprite_entry(base + 80, None, 80));
            side
        };
        let (id_map, paired) = pair_assets(make(10), make(1000), 10, 10, &DiffOptions::default());
        assert_eq!(paired.len(), 81);
        assert!(paired
            .iter()
            .all(|item| matches!(item.outcome, Outcome::Pair(..))));
        assert_eq!(GLOBAL_TAIL_ROUNDS.with(|count| count.get()), 0);
        assert!(MAX_COMPONENT_ROUNDS.with(|count| count.get()) >= 81);
        assert!(paired.iter().all(|item| !item.key.ends_with(" #2")));
        assert_final_hashes(&id_map, &paired);
    }

    #[test]
    fn mixed_named_unnamed_references_emit_final_stable_hashes() {
        let mut old = SideIndex::default();
        old.unnamed.push(leaf_sprite_entry(20, None, 0));
        old.unnamed.push(unnamed_sprite_entry(21, &[20], 1));
        old.named.insert(
            (Kind::Sprites, "parent".into()),
            vec![named_sprite_entry("parent", 10, 21, 2)],
        );
        let mut new = SideIndex::default();
        new.unnamed.push(leaf_sprite_entry(200, None, 0));
        new.unnamed.push(unnamed_sprite_entry(201, &[200], 1));
        new.named.insert(
            (Kind::Sprites, "parent".into()),
            vec![named_sprite_entry("parent", 100, 201, 2)],
        );
        let (id_map, paired) = pair_assets(old, new, 10, 10, &DiffOptions::default());
        assert_eq!(paired.len(), 3);
        assert_eq!(GLOBAL_TAIL_ROUNDS.with(|count| count.get()), 0);
        for (old_id, new_id) in [(10, 100), (20, 200), (21, 201)] {
            assert!(id_map.get(Side::Old, old_id).is_some());
            assert_eq!(id_map.get(Side::Old, old_id), id_map.get(Side::New, new_id));
        }
        assert_final_hashes(&id_map, &paired);
    }

    #[test]
    fn pair_leftovers_two_pointer_merge_preserves_id_priority() {
        let tag = leak(sprite_tag(1, &[]));
        let item = |id, order| entry(tag, Kind::Sprites, id, "x", "same", order);
        let mut a = vec![item(10, 0), item(20, 1), item(30, 2)];
        let mut b = vec![item(5, 0), item(20, 1), item(30, 2), item(40, 3)];
        let mut pairs = Vec::new();
        pair_leftovers(&mut a, &mut b, &mut pairs);
        let ids = pairs.iter().map(|(a, b)| (a.id, b.id)).collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![
                (Some(20), Some(20)),
                (Some(30), Some(30)),
                (Some(10), Some(5))
            ]
        );
        assert!(a.is_empty());
        assert_eq!(b.iter().map(|e| e.id).collect::<Vec<_>>(), vec![Some(40)]);
    }

    fn button_tag(id: u16, child: u16) -> Tag {
        let mut body = id.to_le_bytes().to_vec();
        body.push(0); // flags
        body.extend(0u16.to_le_bytes()); // action offset
        body.push(0x01); // StateUp
        body.extend(child.to_le_bytes());
        body.extend(1u16.to_le_bytes()); // depth
        body.push(0); // identity MATRIX
        body.push(0); // identity CXFORMWITHALPHA
        body.push(0); // CharacterEndFlag
        Tag::new(code::DEFINE_BUTTON2, body)
    }

    fn unnamed_button_entry(id: u16, child: u16, order: usize) -> AssetEntry<'static> {
        let tag = leak(button_tag(id, child));
        let (hash, bytes) = button_hash(tag, None);
        let mut entry = entry(tag, Kind::Buttons, id, "", &hash, order);
        entry.name = None;
        entry.bytes = bytes;
        entry
    }

    #[test]
    fn cyclic_anonymous_sprites_pair_under_pure_id_shift() {
        let make_old = || {
            let mut side = SideIndex::default();
            for (order, (id, child)) in [(10u16, 11u16), (11, 10)].into_iter().enumerate() {
                side.unnamed.push(unnamed_sprite_entry(id, &[child], order));
            }
            side
        };
        let make_new = || {
            let mut side = SideIndex::default();
            for (order, (id, child)) in [(20u16, 21u16), (21, 20)].into_iter().enumerate() {
                side.unnamed.push(unnamed_sprite_entry(id, &[child], order));
            }
            side
        };
        for (a, b) in [(make_old(), make_new()), (make_new(), make_old())] {
            let (id_map, paired) = pair_assets(a, b, 10, 10, &DiffOptions::default());
            assert_eq!(paired.len(), 2, "{}", paired_summary(&paired));
            assert!(
                paired.iter().all(|item| matches!(item.outcome, Outcome::Pair(..))),
                "an anonymous reference cycle must pair under a pure id shift: {}", paired_summary(&paired)
            );
            for item in &paired {
                if let Outcome::Pair(o, n) = &item.outcome {
                    assert_eq!(o.hash, n.hash, "paired cycle members must hash equal");
                    assert!(id_map.get(Side::Old, o.id.unwrap()).is_some());
                    assert_eq!(
                        id_map.get(Side::Old, o.id.unwrap()),
                        id_map.get(Side::New, n.id.unwrap())
                    );
                }
            }
            assert_final_hashes(&id_map, &paired);
        }
    }

    #[test]
    fn sprite_depending_on_late_paired_button_is_repaired() {
        // Sprite S(10) places button B(20); B places anonymous leaf C(30). C pairs by its
        // empty structure in stage 4, then B is re-paired from its leftover once C's canonical
        // exists. S was already decided as Removed/Added with B still unpaired, so the mutual
        // tail must re-pair S after B becomes canonical.
        let mut old = SideIndex::default();
        old.unnamed.push(unnamed_sprite_entry(10, &[20], 0));
        old.unnamed.push(unnamed_sprite_entry(30, &[], 1));
        old.unnamed.push(unnamed_button_entry(20, 30, 2));
        let mut new = SideIndex::default();
        new.unnamed.push(unnamed_sprite_entry(110, &[120], 0));
        new.unnamed.push(unnamed_sprite_entry(130, &[], 1));
        new.unnamed.push(unnamed_button_entry(120, 130, 2));

        let (id_map, paired) = pair_assets(old, new, 10, 10, &DiffOptions::default());
        assert_eq!(paired.len(), 3, "{}", paired_summary(&paired));
        assert!(
            paired.iter().all(|item| matches!(item.outcome, Outcome::Pair(..))),
            "the sprite depending on the re-paired button must pair too: {}", paired_summary(&paired)
        );
        for (old_id, new_id) in [(10, 110), (30, 130), (20, 120)] {
            assert_eq!(
                id_map.get(Side::Old, old_id),
                id_map.get(Side::New, new_id),
                "canonical mismatch for {old_id}->{new_id}"
            );
        }
        assert_final_hashes(&id_map, &paired);
    }

    #[test]
    fn mutually_dependent_button_and_sprite_cycle_pair_converges() {
        // S(10) places B(20), and B(20) places S(10): the button/sprite dependency is a true
        // cycle across stages 3 and 4. Both id-shifted definitions must converge and pair.
        let make = |sid: u16, bid: u16| {
            let mut side = SideIndex::default();
            side.unnamed.push(unnamed_sprite_entry(sid, &[bid], 0));
            side.unnamed.push(unnamed_button_entry(bid, sid, 1));
            side
        };
        for (old, new) in [(make(10, 20), make(110, 120)), (make(110, 120), make(10, 20))] {
            let (id_map, paired) = pair_assets(old, new, 10, 10, &DiffOptions::default());
            assert_eq!(paired.len(), 2, "{}", paired_summary(&paired));
            assert!(
                paired.iter().all(|item| matches!(item.outcome, Outcome::Pair(..))),
                "mutually dependent anonymous button+sprite must pair: {}", paired_summary(&paired)
            );
            assert_final_hashes(&id_map, &paired);
        }
    }

    #[test]
    fn different_button_and_sprite_are_not_mispaired() {
        // The new button places a sprite with a different timeline (two frames), so the two
        // buttons and the two sprites are genuinely different assets and must not be paired
        // by the anonymous cycle/peer heuristics.
        let old = {
            let mut side = SideIndex::default();
            side.unnamed.push(unnamed_sprite_entry(10, &[20], 0));
            side.unnamed.push(unnamed_button_entry(20, 10, 1));
            side
        };
        let new = {
            let mut side = SideIndex::default();
            // Two placements change the sprite's reference-free structure digest.
            side.unnamed.push(unnamed_sprite_entry(110, &[120, 120], 0));
            // Button with a different placement depth (2 instead of 1).
            let mut body = button_tag(120, 110).body;
            // body layout: id(2), flags(1), action offset(2), state(1), child(2), depth(2).
            body[8] = 2;
            body[9] = 0;
            let tag = leak(Tag::new(code::DEFINE_BUTTON2, body));
            let (hash, bytes) = button_hash(tag, None);
            let mut b = entry(tag, Kind::Buttons, 120, "", &hash, 1);
            b.name = None;
            b.bytes = bytes;
            side.unnamed.push(b);
            side
        };
        let (id_map, paired) = pair_assets(old, new, 10, 10, &DiffOptions::default());
        assert!(
            paired
                .iter()
                .any(|item| matches!(item.outcome, Outcome::Removed(_))),
            "genuinely different sprites/buttons must stay removed: {}", paired_summary(&paired)
        );
        assert!(
            paired
                .iter()
                .any(|item| matches!(item.outcome, Outcome::Added(_))),
            "genuinely different sprites/buttons must stay added: {}", paired_summary(&paired)
        );
        assert!(id_map.get(Side::Old, 10).is_none());
        assert!(id_map.get(Side::Old, 20).is_none());
    }

    #[test]
    fn iterative_tarjan_handles_deep_named_sprite_chain_and_cycle_without_stack_overflow() {
        // 1600-deep named sprite chain: s0000 -> s0001 -> ... -> s1599, plus a 3-node cycle
        // c0 -> c1 -> c2 -> c0 anchored off s0000. On a 2 MiB thread stack, deep recursive DFS
        // would risk stack exhaustion; iterative Tarjan resolves the entire DAG in 1 round per
        // acyclic component and converges the cycle cleanly.
        const DEPTH: u16 = 1600;
        let build = |base: u16| {
            let mut side = SideIndex::default();
            for i in 0..DEPTH {
                let name = format!("s{i:04}");
                let id = base + i;
                let entry = if i + 1 < DEPTH {
                    named_sprite_entry(&name, id, base + i + 1, usize::from(i))
                } else {
                    leaf_sprite_entry(id, Some(&name), usize::from(i))
                };
                side.named.insert((Kind::Sprites, name), vec![entry]);
            }
            let cbase = base + DEPTH + 10;
            for (idx, (name, target)) in [
                ("c0", cbase + 1),
                ("c1", cbase + 2),
                ("c2", cbase),
            ]
            .into_iter()
            .enumerate()
            {
                side.named.insert(
                    (Kind::Sprites, name.into()),
                    vec![named_sprite_entry(
                        name,
                        cbase + idx as u16,
                        target,
                        usize::from(DEPTH) + idx,
                    )],
                );
            }
            side
        };

        let (id_map, paired) = pair_assets(build(10), build(5000), 10, 10, &DiffOptions::default());
        assert_eq!(paired.len(), usize::from(DEPTH) + 3);
        assert_eq!(GLOBAL_TAIL_ROUNDS.with(|count| count.get()), 0);
        for i in 0..DEPTH {
            assert_eq!(
                id_map.get(Side::Old, 10 + i),
                id_map.get(Side::New, 5000 + i),
                "depth {i} must pair symmetrically"
            );
        }
        for i in 0..3u16 {
            assert_eq!(
                id_map.get(Side::Old, 10 + DEPTH + 10 + i),
                id_map.get(Side::New, 5000 + DEPTH + 10 + i),
                "cycle node {i} must pair symmetrically"
            );
        }
        assert_final_hashes(&id_map, &paired);
    }
}
