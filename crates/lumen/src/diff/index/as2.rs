//! AS1/2 script indexing.
//!
//! AS1/2 actions live in timeline and sprite tags rather than in an ABC pool, so the index
//! walks those tag payloads and groups the resulting action blocks by their export path.

use std::cmp::Ordering;

use super::*;
use crate::action::scripts::{Kind, Source};
use crate::diff::as2_layout as scripts;
use crate::diff::pcode_norm::CanonEncoder;

pub(in crate::diff) struct As2Entry {
    pub source: Source,
    pub digest: [u8; 32],
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::diff) struct As2Key {
    character: String,
    pub kind: Kind,
    frame: usize,
    depth: u16,
    /// Readable event header (for display), plus the exact raw event flags/key bytes so that
    /// two records that format to the same header text (aliased event bits, dropped key, or a
    /// malformed record sharing the label) still pair by distinct keys.
    header: String,
    raw_flags: Vec<u8>,
    raw_key: Option<u8>,
    duplicate: usize,
}

fn kind_rank(kind: Kind) -> u8 {
    match kind {
        Kind::DoAction => 0,
        Kind::DoInitAction => 1,
        Kind::Button => 2,
        Kind::ButtonCond => 3,
        Kind::ClipAction => 4,
    }
}

impl PartialOrd for As2Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for As2Key {
    fn cmp(&self, other: &Self) -> Ordering {
        self.character
            .cmp(&other.character)
            .then_with(|| kind_rank(self.kind).cmp(&kind_rank(other.kind)))
            .then_with(|| self.frame.cmp(&other.frame))
            .then_with(|| self.depth.cmp(&other.depth))
            .then_with(|| self.header.cmp(&other.header))
            .then_with(|| self.raw_flags.cmp(&other.raw_flags))
            .then_with(|| self.raw_key.cmp(&other.raw_key))
            .then_with(|| self.duplicate.cmp(&other.duplicate))
    }
}

impl As2Key {
    pub fn display(&self) -> String {
        let prefix = if self.character.is_empty() {
            String::new()
        } else {
            format!("{}/", self.character)
        };
        let mut name = match self.kind {
            Kind::DoAction => format!("{prefix}frame_{}/DoAction", self.frame),
            Kind::DoInitAction if !self.header.is_empty() => {
                format!("{prefix}DoInitAction {}", self.header)
            }
            Kind::DoInitAction => format!("{prefix}DoInitAction"),
            Kind::Button => format!("{prefix}Button"),
            Kind::ButtonCond => format!("{prefix}{}", self.header),
            Kind::ClipAction => format!("{prefix}frame_{}/ClipAction@{}/{}", self.frame, self.depth, self.header),
        };
        if self.duplicate > 0 {
            name.push_str(&format!(" #{}", self.duplicate + 1));
        }
        name
    }
}

fn malformed_signature(label: &str, bytes: &[u8]) -> String {
    let hash = crate::diff::digest::short(bytes);
    format!("{label} ({} bytes, {:032x})", bytes.len(), hash)
}

/// Returns `Some(tail_start)` when a `DefineButton2` tag declares actions (`offset > 0`) or has
/// a truncated header, and condition parsing failed or stopped before the terminating `size == 0`
/// record.
fn malformed_button2_tail(tag: &Tag, conds: &[(u16, u32, usize, usize)]) -> Option<usize> {
    if tag.body.len() < 5 {
        return Some(0);
    }
    let action_offset = u16::from_le_bytes([tag.body[3], tag.body[4]]);
    if action_offset == 0 {
        return None;
    }
    let Some(&(_, _, last_start, last_end)) = conds.last() else {
        return Some(0);
    };
    let size_at = last_start.checked_sub(4)?;
    let last_size = u16::from_le_bytes([tag.body[size_at], tag.body[size_at + 1]]);
    if last_size != 0 {
        return Some(last_end.min(tag.body.len()));
    }
    None
}

/// Returns `Some(tail_start)` when a `PlaceObject2/3/4` tag has `PlaceFlagHasClipActions` set
/// and clip-action parsing stopped before the terminating `0` `ClipEventFlags` record.
fn malformed_clip_tail(
    tag: &Tag,
    version: u8,
    records: &[(u32, u32, usize, usize)],
    all_at: usize,
) -> Option<usize> {
    let has_clip_actions = tag.body.first().is_some_and(|&f1| f1 & 0x80 != 0);
    if !has_clip_actions {
        return None;
    }
    let flag_len = if version >= 6 { 4 } else { 2 };
    let cursor = records
        .last()
        .map(|&(_, _, _, end)| end)
        .unwrap_or_else(|| all_at.saturating_add(flag_len));
    let Some(term) = tag.body.get(cursor..cursor.saturating_add(flag_len)) else {
        return Some(cursor.min(tag.body.len()));
    };
    let mut flags = (u32::from(term[0]) << 24) | (u32::from(term[1]) << 16);
    if flag_len == 4 {
        flags |= (u32::from(term[2]) << 8) | u32::from(term[3]);
    }
    if flags & 0xffff_0700 != 0 {
        return Some(cursor.min(tag.body.len()));
    }
    None
}

pub(in crate::diff) fn as2_index(
    swf: &Swf,
    side: Side,
    id_map: &IdMap,
    deobfuscate: bool,
    show_non_semantic: bool,
) -> BTreeMap<As2Key, As2Entry> {
    use crate::tags::code::*;

    let names = Names::new(swf);
    let character = |tag: &Tag, fallback: &str| {
        let id = tag.character_id().unwrap_or(0);
        if let Some(exported) = names.export.get(&id).filter(|s| !s.is_empty()) {
            return exported.clone();
        }
        if !show_non_semantic && id != 0 {
            if let Some(CanonicalId(cid)) = id_map.get(side, id) {
                return format!("{fallback}_canon_{cid}");
            }
        }
        format!("{fallback}_{id}")
    };
    let mut entries = BTreeMap::new();
    let mut current = BTreeMap::new();
    let version = swf.header.version;
    let mut canonical = Vec::new();
    swf.walk(|path, tag| {
        let parent = &path[..path.len() - 1];
        let frame = current.entry(parent.to_vec()).or_insert(1usize);
        let mut add = |kind,
                       index,
                       start,
                       end,
                       key_header: Option<String>,
                       source_header: Option<String>,
                       event_flags: Vec<u8>,
                       event_key: Option<u8>,
                       depth,
                       raw_malformed: bool| {
            let (character, frame) = match kind {
                Kind::DoInitAction => (character(tag, "sprite"), 0),
                Kind::Button | Kind::ButtonCond => (character(tag, &tag.name()), 0),
                _ => (swf.tag(parent).map_or_else(String::new, |t| character(t, &t.name())), *frame),
            };
            let mut key = As2Key {
                character,
                kind,
                frame,
                depth,
                header: key_header.unwrap_or_default(),
                raw_flags: event_flags.clone(),
                raw_key: event_key,
                duplicate: 0,
            };
            while entries.contains_key(&key) {
                key.duplicate += 1;
            }
            let name = match kind {
                Kind::DoAction => "DoAction",
                Kind::DoInitAction => "DoInitAction",
                Kind::Button | Kind::ButtonCond => "Button",
                Kind::ClipAction => "ClipAction",
            };
            let source = Source {
                tag: path.to_vec(),
                kind,
                index,
                start,
                end,
                label: name.into(),
                export_name: name.into(),
                header: source_header,
            };
            canonical.clear();
            let mut out = CanonEncoder::new(&mut canonical, 5);
            // The digest covers only the raw action record bytes plus the record's real event
            // flags/key bytes; the SWF header version is not part of the script's content.
            // Malformed records are still hashed byte-for-byte so truncation evidence stays.
            out.bytes(&event_flags);
            match event_key {
                Some(key) => {
                    out.byte(1);
                    out.byte(key);
                }
                None => out.byte(0),
            }
            if deobfuscate && !raw_malformed {
                out.bytes(&source.actions_with(swf, true).to_bytes());
            } else {
                out.bytes(tag.body.get(start..end).unwrap_or(&[]));
            }
            entries.insert(
                key,
                As2Entry {
                    source,
                    digest: crate::diff::digest::content(&canonical),
                },
            );
        };
        match tag.code {
            SHOW_FRAME => *frame += 1,
            DO_ACTION => add(
                Kind::DoAction,
                0,
                0,
                tag.body.len(),
                None,
                None,
                Vec::new(),
                None,
                0,
                false,
            ),
            DO_INIT_ACTION => {
                if tag.body.len() < 2 {
                    let label = "<truncated DoInitAction>";
                    add(
                        Kind::DoInitAction,
                        0,
                        0,
                        tag.body.len(),
                        Some(label.into()),
                        Some(malformed_signature(label, &tag.body)),
                        Vec::new(),
                        None,
                        0,
                        true,
                    );
                } else {
                    add(
                        Kind::DoInitAction,
                        0,
                        2,
                        tag.body.len(),
                        None,
                        None,
                        Vec::new(),
                        None,
                        0,
                        false,
                    );
                }
            }
            DEFINE_BUTTON => {
                if let Some(start) = scripts::button_actions_start(tag) {
                    add(
                        Kind::Button,
                        0,
                        start,
                        tag.body.len(),
                        None,
                        None,
                        Vec::new(),
                        None,
                        0,
                        false,
                    );
                } else {
                    let label = "<malformed DefineButton>";
                    add(
                        Kind::Button,
                        0,
                        0,
                        tag.body.len(),
                        Some(label.into()),
                        Some(malformed_signature(label, &tag.body)),
                        Vec::new(),
                        None,
                        0,
                        true,
                    );
                }
            }
            DEFINE_BUTTON2 => {
                let conds = scripts::button_conds(tag);
                let tail = malformed_button2_tail(tag, &conds);
                let count = conds.len();
                for (i, (flags, key, start, end)) in conds.into_iter().enumerate() {
                    let header = scripts::button_header(flags, key, false);
                    let raw_flags = flags.to_be_bytes().to_vec();
                    let raw_key = Some(key as u8);
                    add(
                        Kind::ButtonCond,
                        i,
                        start,
                        end,
                        Some(header.clone()),
                        Some(header),
                        raw_flags,
                        raw_key,
                        0,
                        false,
                    );
                }
                if let Some(tail_start) = tail {
                    let label = "<malformed DefineButton2>";
                    let raw = tag.body.get(tail_start..).unwrap_or(&[]);
                    add(
                        Kind::ButtonCond,
                        count,
                        tail_start,
                        tag.body.len(),
                        Some(label.into()),
                        Some(malformed_signature(label, raw)),
                        Vec::new(),
                        None,
                        0,
                        true,
                    );
                }
            }
            PLACE_OBJECT2 | PLACE_OBJECT3 | PLACE_OBJECT4 => {
                if let Some((_, depth, records, all_at)) = scripts::clip_actions(tag, version) {
                    let tail = malformed_clip_tail(tag, version, &records, all_at);
                    let flag_len = if version >= 6 { 4 } else { 2 };
                    let count = records.len();
                    for (i, (flags, key, start, end)) in records.into_iter().enumerate() {
                        let header = scripts::clip_header(flags, key, false);
                        let raw_flags = flags.to_le_bytes()[..flag_len].to_vec();
                        let raw_key = (flags & (1 << (31 - 22)) != 0).then_some(key as u8);
                        add(
                            Kind::ClipAction,
                            i,
                            start,
                            end,
                            Some(header.clone()),
                            Some(header),
                            raw_flags,
                            raw_key,
                            depth,
                            false,
                        );
                    }
                    if let Some(tail_start) = tail {
                        let label = "<malformed ClipAction>";
                        let raw = tag.body.get(tail_start..).unwrap_or(&[]);
                        add(
                            Kind::ClipAction,
                            count,
                            tail_start,
                            tag.body.len(),
                            Some(label.into()),
                            Some(malformed_signature(label, raw)),
                            Vec::new(),
                            None,
                            depth,
                            true,
                        );
                    }
                } else if tag.body.first().is_some_and(|&f1| f1 & 0x80 != 0) {
                    let po3 = tag.code == PLACE_OBJECT3 || tag.code == PLACE_OBJECT4;
                    let depth_ofs = if po3 { 2 } else { 1 };
                    let depth = tag
                        .body
                        .get(depth_ofs..depth_ofs + 2)
                        .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
                    let label = "<malformed ClipAction>";
                    add(
                        Kind::ClipAction,
                        0,
                        0,
                        tag.body.len(),
                        Some(label.into()),
                        Some(malformed_signature(label, &tag.body)),
                        Vec::new(),
                        None,
                        depth,
                        true,
                    );
                }
            }
            _ => {}
        }
    });
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tags::code;

    fn index_tags(tags: Vec<Tag>) -> BTreeMap<As2Key, As2Entry> {
        let swf = Swf::new(8, Default::default(), 24.0, 1, tags);
        as2_index(&swf, Side::Old, &IdMap::default(), false, false)
    }

    #[test]
    fn malformed_doinitaction_button_and_clip_actions_are_preserved_not_dropped() {
        // 1. Truncated 1-byte DoInitAction preserves the header byte in both key/header & digest.
        let init_a = index_tags(vec![Tag::new(code::DO_INIT_ACTION, vec![0x81])]);
        let init_b = index_tags(vec![Tag::new(code::DO_INIT_ACTION, vec![0x82])]);
        assert_eq!(init_a.len(), 1);
        assert_eq!(init_b.len(), 1);
        let (ka, ea) = init_a.iter().next().unwrap();
        let (kb, eb) = init_b.iter().next().unwrap();
        assert!(ka == kb, "truncated DoInitAction entries should pair on key");
        assert_ne!(ea.digest, eb.digest);
        assert_ne!(ea.source.header, eb.source.header);

        // 2. Corrupt DefineButton (`button_actions_start == None`) is preserved, not dropped.
        let btn_a = index_tags(vec![Tag::new(code::DEFINE_BUTTON, vec![1, 0, 0x01])]);
        let btn_b = index_tags(vec![Tag::new(code::DEFINE_BUTTON, vec![1, 0, 0x02])]);
        assert_eq!(btn_a.len(), 1);
        assert_ne!(
            btn_a.values().next().unwrap().digest,
            btn_b.values().next().unwrap().digest
        );

        // 3. Corrupt DefineButton2 (action_offset > 0, truncated records) is preserved.
        let btn2_a = index_tags(vec![Tag::new(code::DEFINE_BUTTON2, vec![1, 0, 0, 5, 0, 0x01])]);
        let btn2_b = index_tags(vec![Tag::new(code::DEFINE_BUTTON2, vec![1, 0, 0, 5, 0, 0x02])]);
        assert_eq!(btn2_a.len(), 1);
        assert_ne!(
            btn2_a.values().next().unwrap().digest,
            btn2_b.values().next().unwrap().digest
        );

        // 4. Corrupt PlaceObject2 with HasClipActions (0x80) and truncated body is preserved.
        let clip_a = index_tags(vec![Tag::new(code::PLACE_OBJECT2, vec![0x80, 1, 0, 0xaa])]);
        let clip_b = index_tags(vec![Tag::new(code::PLACE_OBJECT2, vec![0x80, 1, 0, 0xbb])]);
        assert_eq!(clip_a.len(), 1);
        assert_ne!(
            clip_a.values().next().unwrap().digest,
            clip_b.values().next().unwrap().digest
        );

        // Clean PlaceObject2 WITHOUT HasClipActions still produces 0 AS2 entries.
        let clean_po2 = index_tags(vec![Tag::new(code::PLACE_OBJECT2, vec![0x02, 1, 0, 2, 0])]);
        assert!(clean_po2.is_empty());
    }
}
