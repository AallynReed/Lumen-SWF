//! Asset-side diff regressions: companion-tag hashing, id-map timeline reference alignment,
//! PlaceObject3/4 ClassName variable-length parsing, and orphan companion warnings.

#[path = "support/swf_diff.rs"]
mod support;

use lumen::diff::{
    diff_swfs, write_unified, AssetChange, BindingChange, BindingKind, DiffKind, DiffOptions,
    RenderOptions,
};
use lumen::export::Kind;
use lumen::tags::code;
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf, Tag};
use support::{binary, export_name};
use support::abc_validate::AbcFixtureDefectKind as Defect;

fn swf(version: u8, tags: Vec<Tag>) -> Swf {
    support::build_swf(version, 24.0, 1, tags)
}

fn sprite(id: u16, children: Vec<Tag>) -> Tag {
    // A sprite control stream is a complete timeline: its frame-count header must match
    // its ShowFrame tags and the stream terminates with exactly one End tag.
    let frame_count = children
        .iter()
        .filter(|tag| tag.code == code::SHOW_FRAME)
        .count() as u16;
    let mut stream: Vec<Tag> = children
        .into_iter()
        .filter(|tag| tag.code != code::END)
        .collect();
    stream.push(Tag::new(code::END, vec![]));
    let mut body = id.to_le_bytes().to_vec();
    body.extend(frame_count.to_le_bytes());
    body.extend(tag_stream(&stream));
    Tag::new(code::DEFINE_SPRITE, body)
}

fn tag_stream(tags: &[Tag]) -> Vec<u8> {
    let mut writer = lumen::io::Writer::new();
    for tag in tags {
        tag.write(&mut writer);
    }
    writer.data
}

/// PlaceObject2 placing `character` at `depth` (flags: has character, has nothing else).
fn place2(depth: u16, character: u16) -> Tag {
    let mut body = vec![0x02];
    body.extend(depth.to_le_bytes());
    body.extend(character.to_le_bytes());
    Tag::new(code::PLACE_OBJECT2, body)
}

/// PlaceObject3 with a ClassName (has-class-name flag) and a character id, nothing else set.
/// The ClassName string is variable length; the character id follows it.
fn place3(depth: u16, class_name: &str, character: u16) -> Tag {
    let mut body = vec![0x02, 0x08]; // f1: has character; f2: has class name
    body.extend(depth.to_le_bytes());
    body.extend_from_slice(class_name.as_bytes());
    body.push(0);
    body.extend(character.to_le_bytes());
    Tag::new(code::PLACE_OBJECT3, body)
}

/// PlaceObject4: as PlaceObject3 plus a non-empty AMF3 tail (a plain string).
fn place4(depth: u16, class_name: &str, character: u16, amf: &[u8]) -> Tag {
    let mut body = vec![0x02, 0x08];
    body.extend(depth.to_le_bytes());
    body.extend_from_slice(class_name.as_bytes());
    body.push(0);
    body.extend(character.to_le_bytes());
    body.extend_from_slice(amf);
    Tag::new(code::PLACE_OBJECT4, body)
}

#[test]
fn image_placement_reads_character_matrix_and_clip_actions_after_class_name() {
    for placement_code in [code::PLACE_OBJECT3, code::PLACE_OBJECT4] {
        let make = |character: u16, actions: [u8; 2]| {
            let mut body = vec![0x86, 0x10, 7, 0];
            body.extend_from_slice(b"ImageClass");
            body.push(0);
            body.extend(character.to_le_bytes());
            body.extend([0, 0, 0]); // identity matrix and ClipActions reserved word
            body.extend([0x80, 0, 0, 0, 0x80, 0, 0, 0]); // keyUp
            body.extend(2u32.to_le_bytes());
            body.extend(actions);
            body.extend([0; 4]);
            if placement_code == code::PLACE_OBJECT4 {
                body.extend(amf3_str("metadata"));
            }
            // PlaceObject4 is only valid in SWF 19 and later; PlaceObject3 needs SWF 8.
            let version = if placement_code == code::PLACE_OBJECT4 { 19 } else { 10 };
            swf(version, vec![binary(character, b"image"), Tag::new(placement_code, body)])
        };
        let old = make(0x1234, [0x07, 0]); // Stop, End
        let new = make(0x4567, [0x07, 0]); // same clip actions; character id shifted
        let expected_version = if placement_code == code::PLACE_OBJECT4 { 19 } else { 10 };
        assert_eq!(old.header.version, expected_version);
        assert_eq!(new.header.version, expected_version);
        let opts = assets_only(&[DiffKind::Export(Kind::Frames)]);
        for (a, b) in [(&old, &new), (&new, &old)] {
            let report = diff_swfs(a, b, &opts).unwrap();
            assert!(!report.has_differences(), "{report:#?}");
        }

        // Changing the clip action bytes after the variable-length ClassName and matrix must
        // surface as a script edit, proving the diff reader found ClipActions past both fields
        // (and tolerated PlaceObject4's trailing AMF3 block).
        let edited = make(0x1234, [0x06, 0]); // Play, End
        let scripts_only = DiffOptions {
            kinds: [DiffKind::Export(Kind::Scripts)].into_iter().collect(),
            ..DiffOptions::default()
        };
        let report = diff_swfs(&old, &edited, &scripts_only).unwrap();
        assert!(report.has_differences(), "{report:#?}");
        assert_eq!(report.scripts.len(), 1, "{report:#?}");
        let mut text = Vec::new();
        write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.contains("-   stop();") && text.contains("+   play();"),
            "{text}"
        );
    }
}

/// A small AMF3 string payload for PlaceObject4 tails.
fn amf3_str(s: &str) -> Vec<u8> {
    let mut v = vec![0x06];
    // U29 string encoding: (len << 1) | 1, plain for short strings.
    v.push(((s.len() as u8) << 1) | 1);
    v.extend_from_slice(s.as_bytes());
    v
}

fn remove_object(depth: u16, character: u16) -> Tag {
    let mut body = character.to_le_bytes().to_vec();
    body.extend(depth.to_le_bytes());
    Tag::new(code::REMOVE_OBJECT, body)
}

fn start_sound(sound: u16) -> Tag {
    let mut body = sound.to_le_bytes().to_vec();
    body.push(0); // no sound info
    Tag::new(code::START_SOUND, body)
}

/// DefineFontName: font id, name, copyright — display metadata attached to a font.
fn font_name(font: u16, name: &str) -> Tag {
    let mut body = font.to_le_bytes().to_vec();
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.push(0); // empty copyright
    Tag::new(code::DEFINE_FONT_NAME, body)
}

/// DefineFontAlignZones for a one-glyph DefineFont2: font id, one byte holding the
/// 2-bit CSMTableHint followed by six reserved zero bits, then one ZoneRecord matching
/// the font's glyph count (NumZoneData, ZoneData words, ZoneMask).
fn font_align_zones(font: u16, csm_table_hint: u8, zone_data: [u32; 2], zone_mask: u8) -> Tag {
    let mut body = font.to_le_bytes().to_vec();
    body.push((csm_table_hint & 0x03) << 6);
    body.push(zone_data.len() as u8);
    for word in zone_data {
        body.extend(word.to_le_bytes());
    }
    body.push(zone_mask);
    Tag::new(code::DEFINE_FONT_ALIGN_ZONES, body)
}

/// DefineFontInfo2 with the SWF-defined length-prefixed name (length includes the NUL
/// terminator), one byte of flags, a language code and a wide code table entry.
fn font_info2(font: u16, name: &str, flags: u8, language: u8, code_unit: u16) -> Tag {
    let mut body = font.to_le_bytes().to_vec();
    body.push((name.len() + 1) as u8);
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.push(flags);
    body.push(language);
    body.extend(code_unit.to_le_bytes());
    Tag::new(code::DEFINE_FONT_INFO2, body)
}

/// One-glyph DefineFont (v1): the first offset is twice the glyph count. The empty glyph is
/// a zero fill/line bit pair followed by the end shape record.
fn font_v1(font: u16) -> Tag {
    let mut body = font.to_le_bytes().to_vec();
    body.extend(2u16.to_le_bytes());
    body.extend([0u8, 0u8]);
    Tag::new(code::DEFINE_FONT, body)
}

/// One-glyph DefineFont2 with a proper length-prefixed name, 16-bit offsets and a wide
/// code table. This is the font target the companion tags require: one glyph means
/// DefineFontAlignZones carries exactly one ZoneRecord.
fn font_v2(font: u16, name: &str, code_unit: u16) -> Tag {
    let mut body = font.to_le_bytes().to_vec();
    body.push(0x04); // WideCodes, no layout, 16-bit offsets
    body.push(0); // language code
    body.push((name.len() + 1) as u8);
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.extend(1u16.to_le_bytes()); // one glyph
    body.extend(4u16.to_le_bytes()); // offset table size (two UI16 entries)
    body.extend(6u16.to_le_bytes()); // code table starts after the two-byte glyph
    body.extend([0u8, 0u8]); // glyph: zero style bits and EndShapeRecord
    body.extend(code_unit.to_le_bytes()); // wide code entry
    Tag::new(code::DEFINE_FONT2, body)
}

/// DefineScalingGrid: character id and a properly bit-packed legal splitter RECT.
fn scaling_grid(character: u16, splitter: Rect) -> Tag {
    let mut w = lumen::io::Writer::new();
    w.u16(character);
    splitter.write(&mut w);
    Tag::new(code::DEFINE_SCALING_GRID, w.data)
}

fn asset<'a>(report: &'a lumen::diff::DiffReport, key: &str) -> Option<&'a lumen::diff::AssetDiff> {
    report.assets.iter().find(|a| a.key == key)
}

fn assets_only(kinds: &[DiffKind]) -> DiffOptions {
    DiffOptions {
        kinds: kinds.iter().copied().collect(),
        show_non_semantic: true,
        ..Default::default()
    }
}

/// A DoABC2 tag carrying an intentionally corrupt ABC payload. The deliberate defect is
/// declared so the shared validation entry does not silently skip these fixtures.
fn corrupt_abc(payload: &[u8], name: &str) -> Tag {
    support::do_abc2_tag_with_defects(
        0,
        name.as_bytes(),
        payload,
        "corrupt ABC asset fixture",
        &[Defect::Malformed],
    )
}

#[test]
fn duplicate_corrupt_abcs_pair_symmetrically_by_hash_and_location() {
    // The first location does not match anything by hash. The other two duplicate
    // payloads must still be paired before falling back to a same-name match.
    let broken = || corrupt_abc(b"broken", "shared");
    let gap = || Tag::new(code::SHOW_FRAME, vec![]);
    let old = swf(10, vec![corrupt_abc(b"old", "shared"), broken(), broken()]);
    let new = swf(10, vec![broken(), gap(), gap(), broken(), corrupt_abc(b"new", "shared")]);
    let opts = assets_only(&[DiffKind::Export(Kind::Scripts)]);
    for (a, b) in [(&old, &new), (&new, &old)] {
        let report = diff_swfs(a, b, &opts).unwrap();
        let mut pairs: Vec<_> = report.incomplete.iter().map(|x| (x.location.as_str(), x.raw_bytes_differ)).collect();
        pairs.sort();
        assert_eq!(pairs, [("[0]<->[1]", Some(false)), ("[0]<->[4]", Some(true)), ("[2]<->[3]", Some(false))]);
    }
}

const GFX_ASSET_CODES: [(u16, Kind); 6] = [
    (code::GFX_DEFINE_EXTERNAL_IMAGE, Kind::Images),
    (code::GFX_DEFINE_EXTERNAL_IMAGE2, Kind::Images),
    (code::GFX_DEFINE_SUB_IMAGE, Kind::Images),
    (code::GFX_DEFINE_EXTERNAL_SOUND, Kind::Sounds),
    (code::GFX_DEFINE_EXTERNAL_STREAM_SOUND, Kind::Sounds),
    (code::GFX_DEFINE_COMPACTED_FONT, Kind::Fonts),
];

// All six listed external/compacted definitions use a leading UI16 character ID. The other
// Iggy tag (513) is the only one with a leading file-type byte, and stays on its special path.
fn gfx_movie(id_offset: u16, payload: u8) -> Swf {
    let mut tags = Vec::new();
    for (i, &(code, _)) in GFX_ASSET_CODES.iter().enumerate() {
        let id = 10 + id_offset + i as u16;
        let mut body = id.to_le_bytes().to_vec();
        if code == code::GFX_DEFINE_SUB_IMAGE {
            body.extend((11 + id_offset).to_le_bytes());
            body.extend([payload, 0, 0, 0, 0, 0, 0, 0]); // x1, y1, x2, y2
        } else {
            body.extend([payload, 0, 0, 0]);
        }
        let tag = Tag::new(code, body);
        assert_eq!(tag.character_id(), Some(id), "raw GFx character ID layout for {code}");
        tags.push(tag);
        tags.push(export_name(id, &format!("gfx.asset.{i}")));
    }
    let external_sound = 13 + id_offset;
    tags.push(start_sound(external_sound));
    tags.push(place2(1, 10 + id_offset));
    swf(10, tags)
}

#[test]
fn gfx_resources_index_and_renormalize_their_character_ids() {
    for (code, _) in GFX_ASSET_CODES {
        assert_eq!(Kind::of(code), None, "external definitions have no standalone exporter");
    }
    let old = gfx_movie(0, 1);
    let new = gfx_movie(100, 1);
    let opts = assets_only(&[
        DiffKind::Export(Kind::Images),
        DiffKind::Export(Kind::Sounds),
        DiffKind::Export(Kind::Fonts),
        DiffKind::Export(Kind::Frames),
    ]);
    for report in [diff_swfs(&old, &new, &opts).unwrap(), diff_swfs(&new, &old, &opts).unwrap()] {
        assert_eq!(report.summary.modified, GFX_ASSET_CODES.len(), "{report:#?}");
        assert_eq!(report.assets.len(), GFX_ASSET_CODES.len(), "{report:#?}");
        assert!(report.assets.iter().all(|a| matches!(a.change, AssetChange::IdShifted { .. })), "{report:#?}");
    }
    let forward = diff_swfs(&old, &new, &opts).unwrap();
    let sound = asset(&forward, "gfx.asset.3");
    assert!(matches!(sound.map(|a| &a.change), Some(AssetChange::IdShifted { old_id: 13, new_id: 113, .. })), "{forward:#?}");
    let frames_only = diff_swfs(&old, &new, &assets_only(&[DiffKind::Export(Kind::Frames)])).unwrap();
    assert!(!frames_only.has_differences(), "GFx targets must feed the IdMap even when filtered out: {frames_only:#?}");

    let edited = gfx_movie(100, 2);
    let report = diff_swfs(&old, &edited, &opts).unwrap();
    assert!(report.assets.iter().all(|a| matches!(a.change, AssetChange::Modified { .. })), "external payload bytes must remain part of the comparison: {report:#?}");

    // DefineSubImage body = characterID, imageId, x1, y1, x2, y2. Only the leading
    // definition ID participates in the scope of this index mapping; imageId is a reference.
    let sub_image = |id: u16, image_id: u16| {
        let mut body = id.to_le_bytes().to_vec();
        body.extend(image_id.to_le_bytes());
        body.extend([0; 8]);
        let mut external = image_id.to_le_bytes().to_vec();
        external.extend([0; 4]);
        swf(10, vec![Tag::new(code::GFX_DEFINE_EXTERNAL_IMAGE2, external), Tag::new(code::GFX_DEFINE_SUB_IMAGE, body)])
    };
    let report = diff_swfs(&sub_image(20, 1), &sub_image(30, 11), &opts).unwrap();
    let sub = report.assets.iter().find(|a| a.key == "images:30").unwrap_or_else(|| panic!("{report:#?}"));
    assert!(matches!(sub.change, AssetChange::IdShifted { old_id: 20, new_id: 30, .. }), "the dependent imageId is not the sub-image definition ID: {report:#?}");
}

#[test]
fn font_info2_metadata_always_uses_wide_character_codes() {
    let movie = |flags: u8, code_unit: u16| {
        let movie = swf(
            10,
            vec![
                font_v1(7),
                font_info2(7, "F", flags, 0, code_unit),
                export_name(7, "face"),
            ],
        );
        let font_tag = movie
            .timeline
            .tags
            .iter()
            .find(|t| t.code == code::DEFINE_FONT)
            .unwrap();
        let parsed = lumen::export::font::Font::read(&movie, font_tag).unwrap();
        assert_eq!(parsed.glyphs.len(), 1);
        // DefineFontInfo2 is a companion of DefineFont (v1) and provides the single
        // wide code entry for its one glyph.
        assert_eq!(parsed.glyphs[0].code, code_unit);
        assert_eq!(parsed.name, "F");
        movie
    };
    for flags in [0x00, 0x01] {
        let old = movie(flags, 0x0041);
        let new = movie(flags, 0x03a9);
        assert_reference_decoder_accepts(&old);
        assert_reference_decoder_accepts(&new);
        let report = diff_swfs(
            &old,
            &new,
            &assets_only(&[DiffKind::Export(Kind::Fonts)]),
        )
        .unwrap();
        assert!(report.warnings.is_empty(), "{report:#?}");
        assert_eq!(report.assets.len(), 1, "{report:#?}");
        let AssetChange::Modified { details, .. } = &asset(&report, "face").unwrap().change else {
            panic!("{report:#?}")
        };
        let mapping = details
            .iter()
            .find(|d| d.field == "DefineFontInfo2 Character mapping")
            .unwrap_or_else(|| panic!("{details:?}"));
        assert_eq!(
            (mapping.old.as_str(), mapping.new.as_str()),
            ("U+0041", "U+03A9"),
            "FontInfo2 CodeTable is always UI16 (flags {flags:#04x})"
        );
        assert!(
            !details.iter().any(|d| d.field == "DefineFontInfo2 Name"),
            "the unchanged font name must not drift into details: {details:?}"
        );
    }
}

#[test]
fn button_v1_filter_and_blend_bits_are_not_read_as_optional_fields() {
    let button = |id: u16, child: u16, depth: u16, flags: u8, tail: &[u8]| {
        let [id_lo, id_hi] = id.to_le_bytes();
        let [child_lo, child_hi] = child.to_le_bytes();
        let [depth_lo, depth_hi] = depth.to_le_bytes();
        let mut body = vec![
            id_lo, id_hi, flags, child_lo, child_hi, depth_lo, depth_hi, 0, // identity MATRIX
            0, // end of button records
        ];
        body.extend_from_slice(tail);
        Tag::new(code::DEFINE_BUTTON, body)
    };
    let opts = assets_only(&[DiffKind::Export(Kind::Buttons)]);

    // Legal DefineButton v1: all four reserved record bits are zero (StateUp is bit 0), and
    // the trailing bytes are a valid ActionList (Stop, End).
    let legal_tail = [0x07, 0x00];
    let old = swf(
        10,
        vec![
            lossless_bitmap(1),
            bitmap_shape(2, 1),
            button(3, 2, 1, 0x01, &legal_tail),
            export_name(3, "button"),
        ],
    );
    let new = swf(
        10,
        vec![
            lossless_bitmap(1),
            bitmap_shape(12, 1),
            button(13, 12, 1, 0x01, &legal_tail),
            export_name(13, "button"),
        ],
    );
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    assert!(
        matches!(
            asset(&report, "button").map(|a| &a.change),
            Some(AssetChange::IdShifted { old_id: 3, new_id: 13, .. })
        ),
        "a legal v1 record must expose its child ID: {report:#?}"
    );
    // Changing only the trailing ActionList keeps the display records identical.
    let action_edit = swf(
        10,
        vec![
            lossless_bitmap(1),
            bitmap_shape(2, 1),
            button(3, 2, 1, 0x01, &[0x06, 0x00]), // Play, End
            export_name(3, "button"),
        ],
    );
    let action_report = diff_swfs(&old, &action_edit, &opts).unwrap();
    assert!(
        !action_report.has_differences(),
        "legal trailing actions are outside the button display hash: {action_report:#?}"
    );
    let modified = swf(
        10,
        vec![
            lossless_bitmap(1),
            bitmap_shape(2, 1),
            button(3, 2, 2, 0x01, &legal_tail),
            export_name(3, "button"),
        ],
    );
    let report = diff_swfs(&old, &modified, &opts).unwrap();
    let AssetChange::Modified { new_bytes, details, .. } = &asset(&report, "button").unwrap().change else {
        panic!("changing button depth is a real change: {report:#?}")
    };
    assert_eq!(*new_bytes, 9, "only the display records are compared");
    assert!(details.is_empty());

    // Deliberately corrupt v1 fixture: the record flags set bits 5..4 to 0x30, the positions
    // that in DefineButton2 mean blend mode and filter list. In v1 they are reserved and must
    // stay ignored rather than consuming optional-field bytes. The tail is also deliberately
    // truncated (ActionPush declares 64 bytes but supplies none), proving the display-record
    // bound stops at the record terminator instead of relying on a well-formed trailer.
    let corrupt_flags = 0x31;
    assert_eq!(
        corrupt_flags & 0x30,
        0x30,
        "the corrupt fixture must exercise both v2 optional-field bit positions"
    );
    let corrupt_tail = [0x96, 0x40, 0x00];
    let corrupt_old = swf(
        10,
        vec![
            lossless_bitmap(1),
            bitmap_shape(2, 1),
            button(3, 2, 1, corrupt_flags, &corrupt_tail),
            export_name(3, "button"),
        ],
    );
    let corrupt_new = swf(
        10,
        vec![
            lossless_bitmap(1),
            bitmap_shape(12, 1),
            button(13, 12, 1, corrupt_flags, &corrupt_tail),
            export_name(13, "button"),
        ],
    );
    let report = diff_swfs(&corrupt_old, &corrupt_new, &opts).unwrap();
    assert!(
        matches!(
            asset(&report, "button").map(|a| &a.change),
            Some(AssetChange::IdShifted { old_id: 3, new_id: 13, .. })
        ),
        "v1 reserved bits must not hide its child ID: {report:#?}"
    );
    let corrupt_modified = swf(
        10,
        vec![
            lossless_bitmap(1),
            bitmap_shape(2, 1),
            button(3, 2, 2, corrupt_flags, &corrupt_tail),
            export_name(3, "button"),
        ],
    );
    let report = diff_swfs(&corrupt_old, &corrupt_modified, &opts).unwrap();
    let AssetChange::Modified { new_bytes, details, .. } = &asset(&report, "button").unwrap().change else {
        panic!("changing button depth is a real change: {report:#?}")
    };
    assert_eq!(*new_bytes, 9, "the display bound stops at the v1 record terminator");
    assert!(details.is_empty());
}

/// A legal splitter RECT for the scaling grid: not all-zero, so the encoded RECT uses more
/// than one byte and moving a single edge changes the companion payload.
fn splitter_rect() -> Rect {
    Rect {
        x_min: 100,
        x_max: 700,
        y_min: 80,
        y_max: 520,
    }
}

/// Installs a valid companion payload fixture built from a real font tag. `font_v2` carries
/// one glyph, which is exactly how many ZoneRecords `DefineFontAlignZones` must provide.
fn font_with_companions(id: u16, name: &str, zone_hint: u8, zone_data: [u32; 2]) -> Swf {
    swf(
        10,
        vec![
            font_v2(id, "Font", 0x0041),
            font_name(id, name),
            font_align_zones(id, zone_hint, zone_data, 3),
            export_name(id, "face"),
        ],
    )
}

/// The reference decoder is used as a parser oracle for companion tag layouts: a malformed
/// DefineFontAlignZones record table or length-prefixed font name fails here rather than
/// slipping through with a silently unparsed payload.
fn assert_reference_decoder_accepts(swf: &Swf) {
    use lumen::asc::flex2::flash::swf::tag_decoder::decode;
    let bytes = swf
        .save(&SaveOptions {
            compression: Compression::None,
            encrypt: false,
        })
        .unwrap();
    decode(&bytes).unwrap_or_else(|error| panic!("reference parser rejected fixture: {}", error.message));
}

#[test]
fn sprite_and_font2_fixtures_have_legal_streams_and_length_prefixed_names() {
    let movie = swf(
        10,
        vec![
            binary(3, b"leaf"),
            sprite(4, vec![place2(1, 3), Tag::new(code::SHOW_FRAME, vec![])]),
            nested_sprite(5, 4),
            sprite(
                6,
                vec![
                    Tag::new(code::SHOW_FRAME, vec![]),
                    Tag::new(code::SHOW_FRAME, vec![]),
                ],
            ),
            font2(7, "TestFont"),
        ],
    );
    for (id, expected_frames) in [(4u16, 1usize), (5, 1), (6, 2)] {
        let tag = movie
            .timeline
            .tags
            .iter()
            .find(|tag| tag.code == code::DEFINE_SPRITE && tag.character_id() == Some(id))
            .unwrap_or_else(|| panic!("missing sprite {id}"));
        let (header_id, declared_frames) = lumen::tags::sprite_header(&tag.body).unwrap();
        assert_eq!(header_id, id);
        assert_eq!(
            declared_frames as usize, expected_frames,
            "sprite {id} header frame count must match its ShowFrame tags"
        );
        let child = tag.sprite.as_ref().expect("parsed child timeline");
        assert!(child.has_end, "sprite {id} child stream must have an End tag");
        assert!(child.trailer.is_empty(), "sprite {id} child stream must not have a trailer");
        assert_eq!(child.tags.iter().filter(|t| t.code == code::END).count(), 1);
        assert_eq!(child.tags.last().unwrap().code, code::END);
        assert_eq!(
            child.tags.iter().filter(|t| t.code == code::SHOW_FRAME).count(),
            expected_frames,
            "sprite {id} child ShowFrame count"
        );
    }
    let font_tag = movie
        .timeline
        .tags
        .iter()
        .find(|tag| tag.code == code::DEFINE_FONT2)
        .unwrap();
    let font = lumen::export::font::Font::read(&movie, font_tag).unwrap();
    assert_eq!(font.name, "TestFont", "font name NUL terminator must not truncate the name");
    assert!(movie.warnings.is_empty(), "{:?}", movie.warnings);
    assert_reference_decoder_accepts(&movie);
}

// ---------------------------------------------------------------------------
// Companion tags fold into the referenced character's asset.
/// A DefineFontName's payload belongs to its font: renaming the font (same glyph table) is a
/// `Modified` on the font asset with a metadata detail, not an orphaned, silent, or duplicated
/// change.
#[test]
fn font_name_edit_is_a_font_asset_change() {
    let old = swf(
        10,
        vec![
            font_v2(7, "Font", 0x0041),
            font_name(7, "Old Name"),
            export_name(7, "face"),
        ],
    );
    let new = swf(
        10,
        vec![
            font_v2(7, "Font", 0x0041),
            font_name(7, "New Name"),
            export_name(7, "face"),
        ],
    );
    assert_reference_decoder_accepts(&old);
    assert_reference_decoder_accepts(&new);
    let report = diff_swfs(
        &old,
        &new,
        &assets_only(&[DiffKind::Export(Kind::Fonts)]),
    )
    .unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    let font = asset(&report, "face").expect("the rename surfaces on the font's asset");
    assert_eq!(font.kind, Kind::Fonts, "{report:#?}");
    assert!(
        matches!(
            font.change,
            AssetChange::Modified {
                old_id: Some(7),
                new_id: Some(7),
                ..
            }
        ),
        "{report:#?}"
    );
    let AssetChange::Modified { details, old_hash, new_hash, .. } = &font.change else {
        unreachable!()
    };
    assert_ne!(old_hash, new_hash, "the renamed companion changes the font identity hash");
    assert!(
        details.iter().any(|d| d.field == "DefineFontName Name"
            && d.old == "Old Name"
            && d.new == "New Name"),
        "the rename shows in metadata details: {details:?}"
    );
    assert_eq!(details.len(), 1, "the companion rename is the only diff field: {details:?}");
    // No duplicate: the only asset entry is the font's own.
    assert_eq!(report.assets.len(), 1, "{report:#?}");
}

/// The companion payload is part of the identity hash: a font whose name changed cannot be
/// reported as byte-identical, and a font whose id moved together with its companion tag stays
/// an `IdShifted` non-semantic pair (same stripped payload on both sides).
#[test]
fn companion_and_id_shift_together_stay_id_shifted() {
    // Font id 3 -> 9, everything else (glyph payload + companion) byte-identical.
    let old = swf(
        10,
        vec![
            font_v2(3, "Font", 0x0041),
            font_name(3, "Same"),
            export_name(3, "face"),
        ],
    );
    let new = swf(
        10,
        vec![
            font_v2(9, "Font", 0x0041),
            font_name(9, "Same"),
            export_name(9, "face"),
        ],
    );
    let report = diff_swfs(
        &old,
        &new,
        &assets_only(&[DiffKind::Export(Kind::Fonts)]),
    )
    .unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    let face = asset(&report, "face").expect("paired by export name");
    assert_eq!(face.kind, Kind::Fonts, "{report:#?}");
    assert!(
        matches!(
            face.change,
            AssetChange::IdShifted {
                old_id: 3,
                new_id: 9,
                ..
            }
        ),
        "same stripped payload with companions: still non-semantic: {report:#?}"
    );
    // Without show_non_semantic the shift is suppressed, not misreported as Modified.
    let plain = DiffOptions {
        kinds: [DiffKind::Export(Kind::Fonts)].into(),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &plain).unwrap();
    assert!(report.assets.is_empty(), "{report:#?}");
    assert_eq!(report.summary.non_semantic_suppressed, 1, "{report:#?}");
}

/// A companion tag whose character is not in the compared set (or absent) becomes a warning,
/// never a silent skip. Both sides of an identical orphan warn, and a one-sided orphan warns
/// only for the side that actually owns it.
#[test]
fn companion_without_character_is_a_warning() {
    // Font id 40 is never defined on either side: each side emits its own warning.
    let old = swf(10, vec![font_name(40, "Ghost")]);
    let new = swf(10, vec![font_name(40, "Ghost")]);
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    assert!(report.assets.is_empty(), "{report:#?}");
    assert_eq!(report.warnings.len(), 2, "one warning per side: {report:#?}");
    let old_warning = report
        .warnings
        .iter()
        .find(|w| w.starts_with("old companion "))
        .unwrap_or_else(|| panic!("missing old-side orphan warning: {report:#?}"));
    let new_warning = report
        .warnings
        .iter()
        .find(|w| w.starts_with("new companion "))
        .unwrap_or_else(|| panic!("missing new-side orphan warning: {report:#?}"));
    for warning in [old_warning, new_warning] {
        assert!(warning.contains("DefineFontName"), "{warning}");
        assert!(
            warning.contains("references character 40 without an indexed asset"),
            "{warning}"
        );
    }
    assert_ne!(old_warning, new_warning, "each side must carry its own warning");

    // The orphan exists only on the old side: the new side has the font that consumes its
    // own companion, so only an old-side warning may appear.
    let old_only = swf(10, vec![font_name(40, "Ghost")]);
    let new_owned = swf(
        10,
        vec![font_v2(40, "Ghost", 0x0041), font_name(40, "Ghost")],
    );
    for (a, b, expected_prefix, absent_prefix) in [
        (&old_only, &new_owned, "old companion ", "new companion "),
        (&new_owned, &old_only, "new companion ", "old companion "),
    ] {
        let report = diff_swfs(a, b, &DiffOptions::default()).unwrap();
        assert_eq!(report.warnings.len(), 1, "{report:#?}");
        let warning = &report.warnings[0];
        assert!(warning.starts_with(expected_prefix), "{report:#?}");
        assert!(warning.contains("references character 40 without an indexed asset"), "{warning}");
        assert!(!warning.starts_with(absent_prefix), "{warning}");
    }
}

/// Two different companion kinds on one character both fold in. A DefineFontAlignZones
/// record table is sized by the font's glyph count, carries a real CSMTableHint and a
/// complete ZoneRecord, and a hint/zone edit changes the font asset's hash.
#[test]
fn multiple_companions_fold_into_one_asset() {
    let same_font = font_with_companions(5, "A", 1, [0x3f80_0000, 0x3f00_0000]);
    assert_reference_decoder_accepts(&same_font);
    let report = diff_swfs(
        &same_font,
        &same_font,
        &assets_only(&[DiffKind::Export(Kind::Fonts)]),
    )
    .unwrap();
    assert!(
        report.assets.is_empty(),
        "identical companions hash equal: {report:#?}"
    );
    assert!(report.warnings.is_empty(), "{report:#?}");

    // Structural sanity for the complete DefineFontAlignZones payload: font id, one byte
    // with the 2-bit CSMTableHint in its high bits, one ZoneRecord for the one-glyph font
    // with two 32-bit zone data words and the X/Y mask.
    let zone_tag = same_font
        .timeline
        .tags
        .iter()
        .find(|t| t.code == code::DEFINE_FONT_ALIGN_ZONES)
        .expect("align zones tag");
    assert_eq!(zone_tag.body.len(), 13, "{:?}", zone_tag.body);
    assert_eq!(u16::from_le_bytes([zone_tag.body[0], zone_tag.body[1]]), 5);
    assert_eq!(zone_tag.body[2], 1 << 6, "CSMTableHint 1 occupies the top two bits");
    assert_eq!(zone_tag.body[3], 2, "one glyph has one zone record with two data words");
    assert_eq!(&zone_tag.body[12..13], &[3], "both X and Y alignment zones are enabled");

    // Editing only the align-zones CSMTableHint shows as the font asset changing.
    let other = font_with_companions(5, "A", 2, [0x3f80_0000, 0x3f00_0000]);
    assert_reference_decoder_accepts(&other);
    let other_zone_tag = other
        .timeline
        .tags
        .iter()
        .find(|t| t.code == code::DEFINE_FONT_ALIGN_ZONES)
        .unwrap();
    assert_eq!(other_zone_tag.body[2], 2 << 6, "CSMTableHint 2 occupies the top two bits");
    let report = diff_swfs(
        &same_font,
        &other,
        &assets_only(&[DiffKind::Export(Kind::Fonts)]),
    )
    .unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    let face = asset(&report, "face").expect("the edited companion surfaces on the font");
    assert_eq!(face.kind, Kind::Fonts, "{report:#?}");
    let AssetChange::Modified {
        old_id,
        new_id,
        old_hash,
        new_hash,
        details,
        ..
    } = &face.change
    else {
        panic!("expected a Modified font for the align-zones edit: {report:#?}");
    };
    assert_eq!((*old_id, *new_id), (Some(5), Some(5)), "{report:#?}");
    assert_ne!(old_hash, new_hash, "the CSMTableHint must be part of the font hash");
    assert_eq!(report.assets.len(), 1, "{report:#?}");
    // DefineFontAlignZones itself has no metadata field beyond Font ID, so it contributes
    // hash bytes rather than a details row; no unrelated font metadata may drift.
    assert!(details.is_empty(), "align-zone edit must not invent metadata diffs: {details:?}");
    // Editing only the ZoneRecord data is also visible.
    let zones_changed = font_with_companions(5, "A", 1, [0x3f80_0000, 0x3f40_0000]);
    assert_reference_decoder_accepts(&zones_changed);
    let report = diff_swfs(
        &same_font,
        &zones_changed,
        &assets_only(&[DiffKind::Export(Kind::Fonts)]),
    )
    .unwrap();
    let AssetChange::Modified {
        old_id: Some(5),
        new_id: Some(5),
        old_hash,
        new_hash,
        details,
        ..
    } = asset(&report, "face").map(|a| &a.change).unwrap()
    else {
        panic!("editing the ZoneRecord data must change the font asset: {report:#?}");
    };
    assert_ne!(old_hash, new_hash, "{report:#?}");
    assert!(details.is_empty(), "zone-data edit must not invent metadata diffs: {details:?}");
}

/// A scaling grid whose RECT changes is a real change of the sprite asset, and a scaling grid
/// on a referenced sprite follows the sprite id shift as one non-semantic pair.
#[test]
fn scaling_grid_follows_sprite_id_shift() {
    let splitter = splitter_rect();
    let movie = |sprite_id: u16, rect: Rect| {
        swf(
            10,
            vec![
                binary(3, b"child"),
                sprite(
                    sprite_id,
                    vec![
                        place2(1, 3),
                        Tag::new(code::SHOW_FRAME, vec![]),
                        Tag::new(code::END, vec![]),
                    ],
                ),
                scaling_grid(sprite_id, rect),
            ],
        )
    };
    let old = movie(4, splitter);
    let new = movie(9, splitter);
    let grid = old
        .timeline
        .tags
        .iter()
        .find(|t| t.code == code::DEFINE_SCALING_GRID)
        .unwrap();
    let mut grid_reader = lumen::io::Reader::new(&grid.body);
    assert_eq!(grid_reader.u16().unwrap(), 4);
    assert_eq!(Rect::read(&mut grid_reader).unwrap(), splitter);
    assert_eq!(grid_reader.remaining(), 0, "the splitter RECT consumes the rest of the tag");
    assert_reference_decoder_accepts(&old);

    let report = diff_swfs(&old, &new, &assets_only(&[DiffKind::Export(Kind::Sprites)])).unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    assert_eq!(report.assets.len(), 1, "the grid must not be reported as a separate asset: {report:#?}");
    assert!(
        matches!(
            &report.assets[0].change,
            AssetChange::IdShifted {
                old_id: 4,
                new_id: 9,
                ..
            }
        ),
        "the sprite with its scaling grid shifts as one non-semantic pair: {report:#?}"
    );

    // Changing only the splitter RECT must alter the sprite's identity hash, proving the
    // corrected companion payload is actually folded into the compared asset.
    let changed_rect = Rect {
        x_max: splitter.x_max + 100,
        ..splitter
    };
    let edited = movie(4, changed_rect);
    assert_reference_decoder_accepts(&edited);
    let report = diff_swfs(&old, &edited, &DiffOptions::default()).unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    let sprite = asset(&report, "sprites:4").expect("the sprite with the edited grid change");
    let AssetChange::Modified {
        old_id,
        new_id,
        old_hash,
        new_hash,
        ..
    } = &sprite.change
    else {
        panic!("a changed splitter RECT is a real sprite change: {report:#?}");
    };
    assert_eq!((*old_id, *new_id), (Some(4), Some(4)), "{report:#?}");
    assert_ne!(old_hash, new_hash, "{report:#?}");

    // The timeline itself is unchanged, so the frames timeline stays clean.
    let frames = diff_swfs(&old, &edited, &frames_only()).unwrap();
    assert!(!frames.has_differences(), "scaling grid is display metadata, not a timeline edit: {frames:#?}");
}

// ---------------------------------------------------------------------------
// Timeline reference alignment through the id map.
// ---------------------------------------------------------------------------

/// A synchronized renumbering (root placements, StartSound, RemoveObject and their targets all
/// moving together) must not report the frame timeline as modified — with `frames` the only
/// compared kind, so the fix cannot depend on any other asset kind being visible.
#[test]
fn synchronized_renumbering_keeps_the_frame_timeline_clean() {
    let old = swf(
        10,
        vec![
            binary(3, b"sound data"),
            binary(4, b"sprite data"),
            place2(1, 3),
            place2(2, 4),
            start_sound(3),
            remove_object(2, 4),
            Tag::new(code::SHOW_FRAME, vec![]),
        ],
    );
    let new = swf(
        10,
        vec![
            binary(13, b"sound data"),
            binary(14, b"sprite data"),
            place2(1, 13),
            place2(2, 14),
            start_sound(13),
            remove_object(2, 14),
            Tag::new(code::SHOW_FRAME, vec![]),
        ],
    );
    for fixture in [&old, &new] {
        assert_eq!(fixture.frame_count, 1, "the explicit root SHOW_FRAME is the whole movie");
        assert_eq!(
            fixture
                .timeline
                .tags
                .iter()
                .filter(|t| t.code == code::SHOW_FRAME)
                .count(),
            1,
            "an existing root frame delimiter must not be duplicated"
        );
        assert_eq!(fixture.timeline.frame_count(), 1);
    }
    // frames only: the renumbered assets themselves are filtered out, but their pairing still
    // feeds the id map.
    let report = diff_swfs(&old, &new, &assets_only(&[DiffKind::Export(Kind::Frames)])).unwrap();
    assert!(
        !report.assets.iter().any(|a| a.kind == Kind::Frames),
        "a synchronized renumbering is not a timeline change: {report:#?}"
    );
    // With show_non_semantic the same run surfaces the renumbering as IdShifted pairs.
    let report = diff_swfs(
        &old,
        &new,
        &assets_only(&[
            DiffKind::Export(Kind::BinaryData),
            DiffKind::Export(Kind::Frames),
        ]),
    )
    .unwrap();
    assert!(
        report.assets.iter().any(|a| matches!(
            a.change,
            AssetChange::IdShifted {
                old_id: 3,
                new_id: 13,
                ..
            }
        )),
        "{report:#?}"
    );
    assert!(
        report.assets.iter().any(|a| matches!(
            a.change,
            AssetChange::IdShifted {
                old_id: 4,
                new_id: 14,
                ..
            }
        )),
        "{report:#?}"
    );
    assert!(
        !report.assets.iter().any(|a| a.kind == Kind::Frames),
        "{report:#?}"
    );
}

#[test]
fn added_assets_keep_export_and_symbol_class_names() {
    let old = swf(10, vec![]);
    let mut symbol = export_name(11, "assets.Linked");
    symbol.code = code::SYMBOL_CLASS;
    let new = swf(
        10,
        vec![
            binary(10, b"exported"),
            export_name(10, "assets.Exported"),
            binary(11, b"linked"),
            symbol,
        ],
    );
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    let keys: Vec<_> = report
        .assets
        .iter()
        .map(|asset| asset.key.as_str())
        .collect();
    assert_eq!(keys, ["assets.Exported", "assets.Linked"], "{report:#?}");
    assert_eq!(report.bindings.len(), 2, "{report:#?}");
    assert!(report.bindings.iter().any(|b| {
        b.kind == BindingKind::ExportAsset
            && b.name == "assets.Exported"
            && matches!(b.change, BindingChange::Added { .. })
    }));
    assert!(report.bindings.iter().any(|b| {
        b.kind == BindingKind::SymbolClass
            && b.name == "assets.Linked"
            && matches!(b.change, BindingChange::Added { .. })
    }));
    assert_eq!(report.summary.added, 4);

    let asset_only = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            kinds: [DiffKind::Export(Kind::BinaryData)].into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(asset_only.bindings.is_empty(), "{asset_only:#?}");
    assert_eq!(asset_only.summary.added, 2);
}

#[test]
fn duplicate_asset_names_get_ordinals_in_baseline_order() {
    let old = swf(
        10,
        vec![
            binary(20, b"old first"),
            binary(10, b"old second"),
            export_name(20, "duplicate"),
            export_name(10, "duplicate"),
        ],
    );
    let new = swf(
        10,
        vec![
            binary(10, b"new second"),
            binary(20, b"new first"),
            binary(30, b"new third"),
            export_name(10, "duplicate"),
            export_name(20, "duplicate"),
            export_name(30, "duplicate"),
        ],
    );
    let digest_is_blake3 = |hash: &str| {
        assert_eq!(hash.len(), 64, "digest must be a full blake3 hex string: {hash}");
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{hash}");
    };
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    let keys: Vec<_> = report
        .assets
        .iter()
        .map(|asset| asset.key.as_str())
        .collect();
    assert_eq!(
        keys,
        ["duplicate", "duplicate #2", "duplicate #3"],
        "{report:#?}"
    );

    // Forward ordinals pair by same character id first, then keep the baseline old walk
    // order: old id 20 -> new id 20, old id 10 -> new id 10, and new id 30 is unpaired.
    let AssetChange::Modified {
        old_id: first_old,
        new_id: first_new,
        old_hash: first_old_hash,
        new_hash: first_new_hash,
        ..
    } = &report.assets[0].change
    else {
        panic!("ordinal 1 must be Modified: {report:#?}");
    };
    assert_eq!((*first_old, *first_new), (Some(20), Some(20)), "{report:#?}");
    digest_is_blake3(first_old_hash);
    digest_is_blake3(first_new_hash);
    assert_ne!(first_old_hash, first_new_hash, "{report:#?}");

    let AssetChange::Modified {
        old_id: second_old,
        new_id: second_new,
        old_hash: second_old_hash,
        new_hash: second_new_hash,
        ..
    } = &report.assets[1].change
    else {
        panic!("ordinal 2 must be Modified: {report:#?}");
    };
    assert_eq!((*second_old, *second_new), (Some(10), Some(10)), "{report:#?}");
    digest_is_blake3(second_old_hash);
    digest_is_blake3(second_new_hash);
    assert_ne!(second_old_hash, second_new_hash, "{report:#?}");

    let AssetChange::Added {
        new_id: third_new,
        new_hash: third_new_hash,
        ..
    } = &report.assets[2].change
    else {
        panic!("ordinal 3 must be Added: {report:#?}");
    };
    assert_eq!(*third_new, Some(30), "{report:#?}");
    digest_is_blake3(third_new_hash);

    // Reverse swaps digests at every ordinal and turns the Added third into the matching
    // Removed; the old walk order now follows the second argument's baseline ids.
    let reverse = diff_swfs(&new, &old, &DiffOptions::default()).unwrap();
    assert_eq!(reverse.assets.len(), 3, "{reverse:#?}");
    let reverse_keys: Vec<_> = reverse
        .assets
        .iter()
        .map(|asset| asset.key.as_str())
        .collect();
    assert_eq!(
        reverse_keys,
        ["duplicate", "duplicate #2", "duplicate #3"],
        "{reverse:#?}"
    );
    let AssetChange::Modified {
        old_id: rev_first_old,
        new_id: rev_first_new,
        old_hash: rev_first_old_hash,
        new_hash: rev_first_new_hash,
        ..
    } = &reverse.assets[0].change
    else {
        panic!("reverse ordinal 1 must be Modified: {reverse:#?}");
    };
    assert_eq!(
        (*rev_first_old, *rev_first_new),
        (Some(10), Some(10)),
        "{reverse:#?}"
    );
    assert_eq!(
        (rev_first_old_hash, rev_first_new_hash),
        (second_new_hash, second_old_hash),
        "reverse ordinal 1 must mirror forward ordinal 2's digests: {reverse:#?}"
    );

    let AssetChange::Modified {
        old_id: rev_second_old,
        new_id: rev_second_new,
        old_hash: rev_second_old_hash,
        new_hash: rev_second_new_hash,
        ..
    } = &reverse.assets[1].change
    else {
        panic!("reverse ordinal 2 must be Modified: {reverse:#?}");
    };
    assert_eq!(
        (*rev_second_old, *rev_second_new),
        (Some(20), Some(20)),
        "{reverse:#?}"
    );
    assert_eq!(
        (rev_second_old_hash, rev_second_new_hash),
        (first_new_hash, first_old_hash),
        "reverse ordinal 2 must mirror forward ordinal 1's digests: {reverse:#?}"
    );

    let AssetChange::Removed {
        old_id: rev_third_old,
        old_hash: rev_third_old_hash,
        ..
    } = &reverse.assets[2].change
    else {
        panic!("reverse ordinal 3 must be Removed: {reverse:#?}");
    };
    assert_eq!(*rev_third_old, Some(30), "{reverse:#?}");
    assert_eq!(rev_third_old_hash, third_new_hash, "{reverse:#?}");

    let fewer = swf(
        10,
        vec![binary(20, b"old first"), export_name(20, "duplicate")],
    );
    let report = diff_swfs(&old, &fewer, &DiffOptions::default()).unwrap();
    assert_eq!(report.assets.len(), 1, "{report:#?}");
    assert_eq!(report.assets[0].key, "duplicate #2");
    let AssetChange::Removed {
        old_id: fewer_old,
        old_hash: fewer_old_hash,
        ..
    } = &report.assets[0].change
    else {
        panic!("the leftover dup ordinal must be Removed: {report:#?}");
    };
    assert_eq!(*fewer_old, Some(10), "{report:#?}");
    assert_eq!(
        fewer_old_hash, second_old_hash,
        "the removed id 10 keeps its baseline digest: {report:#?}"
    );
    let reverse_fewer = diff_swfs(&fewer, &old, &DiffOptions::default()).unwrap();
    assert_eq!(reverse_fewer.assets.len(), 1, "{reverse_fewer:#?}");
    assert_eq!(reverse_fewer.assets[0].key, "duplicate #2");
    let AssetChange::Added {
        new_id: fewer_new,
        new_hash: fewer_new_hash,
        ..
    } = &reverse_fewer.assets[0].change
    else {
        panic!("the reverse leftover dup ordinal must be Added: {reverse_fewer:#?}");
    };
    assert_eq!(*fewer_new, Some(10), "{reverse_fewer:#?}");
    assert_eq!(
        fewer_new_hash, fewer_old_hash,
        "the reverse addition must mirror the removal digest: {reverse_fewer:#?}"
    );
}

#[test]
fn paired_order_cannot_alias_an_unpaired_character_id() {
    // Canonical ids are allocated from 0 in symmetric pair-key order: the anchor pair
    // binary(10)->binary(11) takes CanonicalId(0), so the referenced pair
    // binary(40)->binary(41) takes CanonicalId(1). Old references to raw id 40 therefore
    // resolve to canonical 1. The new frame deliberately references an unrelated, unpaired
    // definition whose raw id is the same number 1. If the paired canonical 1 on the old
    // side aliased the unpaired raw id 1 on the new side, the two timelines would hash
    // equal; both semantic validation and expanded-mode hashing must see the moved reference.
    let timeline = |id: u16| {
        vec![
            place2(1, id),
            place3(2, "pkg.Class", id),
            place4(3, "pkg.Class", id, &amf3_str("payload")),
            remove_object(1, id),
        ]
    };
    let mut old_tags = vec![binary(10, b"anchor"), binary(40, b"paired")];
    old_tags.extend(timeline(40));
    let old = swf(19, old_tags);
    let mut new_tags = vec![
        binary(11, b"anchor"),
        binary(41, b"paired"),
        binary(1, b"unpaired"),
    ];
    new_tags.extend(timeline(1));
    let new = swf(19, new_tags);
    assert_eq!((old.header.version, new.header.version), (19, 19));

    let expanded_frames = assets_only(&[DiffKind::Export(Kind::Frames)]);
    let semantic_frames = DiffOptions {
        kinds: [DiffKind::Export(Kind::Frames)].into(),
        ..Default::default()
    };
    for opts in [&semantic_frames, &expanded_frames] {
        for (a, b) in [(&old, &new), (&new, &old)] {
            let report = diff_swfs(a, b, opts).unwrap();
            assert_eq!(report.assets.len(), 1, "{report:#?}");
            assert_eq!(report.assets[0].key, "frames:root", "{report:#?}");
            let AssetChange::Modified { old_hash, new_hash, .. } = &report.assets[0].change else {
                panic!("an unpaired raw id must not alias a paired canonical id: {report:#?}");
            };
            assert_ne!(old_hash, new_hash, "{report:#?}");
            assert_eq!(report.summary.modified, 1, "{report:#?}");
            assert_eq!(report.summary.non_semantic_suppressed, 0, "{report:#?}");
        }
    }

    // Control: the same pair renumbering whose new frame references the paired raw id 41
    // must stay silent for the frame timeline (paired canonical 1 on both sides), even with
    // an unrelated binary(1) definition present in the movie.
    let mut control_tags = vec![
        binary(11, b"anchor"),
        binary(41, b"paired"),
        binary(1, b"unpaired"),
    ];
    control_tags.extend(timeline(41));
    let control = swf(19, control_tags);
    for opts in [&semantic_frames, &expanded_frames] {
        for (a, b) in [(&old, &control), (&control, &old)] {
            let report = diff_swfs(a, b, opts).unwrap();
            assert!(
                !report.assets.iter().any(|asset| asset.kind == Kind::Frames),
                "paired canonical 1 must follow its renumbering when no raw id aliases it: {report:#?}"
            );
        }
    }
}

fn placed_sprite(id: u16, depth: u16, child: u16) -> Tag {
    sprite(
        id,
        vec![
            place2(depth, child),
            Tag::new(code::SHOW_FRAME, vec![]),
            Tag::new(code::END, vec![]),
        ],
    )
}

#[test]
fn changed_sprite_is_reported_once() {
    let old = swf(10, vec![binary(7, b"child"), placed_sprite(5, 1, 7)]);
    let new = swf(10, vec![binary(7, b"child"), placed_sprite(5, 2, 7)]);
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    assert_eq!(report.assets.len(), 1, "{report:#?}");
    assert_eq!(report.assets[0].key, "sprites:5");
    assert_eq!(report.summary.modified, 1);
}

fn named_sprite_swf(sprite_id: u16, child_id: u16, depth: u16) -> Swf {
    swf(
        10,
        vec![
            binary(child_id, b"child"),
            placed_sprite(sprite_id, depth, child_id),
            export_name(sprite_id, "assets.Sprite"),
            place2(1, sprite_id),
        ],
    )
}

#[test]
fn renumbered_sprite_and_child_keep_timelines_equal() {
    let old = named_sprite_swf(5, 7, 1);
    let new = named_sprite_swf(15, 17, 1);
    let opts = DiffOptions {
        kinds: [
            DiffKind::Export(Kind::Sprites),
            DiffKind::Export(Kind::Frames),
        ]
        .into(),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(!report.has_differences(), "{report:#?}");
    assert_eq!(report.summary.non_semantic_suppressed, 1);
}

#[test]
fn edited_renumbered_sprite_keeps_its_symbol_name() {
    let old = named_sprite_swf(5, 7, 1);
    let new = named_sprite_swf(15, 17, 2);
    let opts = DiffOptions {
        filter: Some("assets.Sprite".into()),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert_eq!(report.assets.len(), 1, "{report:#?}");
    assert_eq!(report.assets[0].key, "assets.Sprite");
    assert_eq!(report.summary.modified, 1);
    assert!(matches!(
        report.assets[0].change,
        AssetChange::Modified {
            old_id: Some(5),
            new_id: Some(15),
            ..
        }
    ));
    // ExportAsset "assets.Sprite" (id 5 -> 15) points to the same canonical sprite and is
    // suppressed as a pure binding ID shift in semantic mode.
    assert_eq!(report.summary.non_semantic_suppressed, 1, "{report:#?}");
    let expanded = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            filter: Some("assets.Sprite".into()),
            show_non_semantic: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(expanded.bindings.len(), 1, "{expanded:#?}");

    let same_ids = named_sprite_swf(5, 7, 2);
    let same_ids_report = diff_swfs(&old, &same_ids, &opts).unwrap();
    let AssetChange::Modified { new_hash, .. } = &report.assets[0].change else {
        unreachable!();
    };
    assert!(
        matches!(
            &same_ids_report.assets[0].change,
            AssetChange::Modified { new_hash: same_ids_sha256, .. } if new_hash == same_ids_sha256
        ),
        "the normalized hash of the edited timeline must ignore file ids"
    );
}

#[test]
fn companion_edits_and_id_shifts_are_mirror_symmetric() {
    let movie = |name, id, extra| {
        swf(
            10,
            vec![
                font_v2(7, "Font", 0x0041),
                font_name(7, name),
                export_name(7, "face"),
                binary(id, b"fixed"),
                export_name(id, "shifted"),
                extra,
            ],
        )
    };
    let old = movie("Old Name", 20, binary(40, b"old only"));
    let new = movie("New Name", 21, binary(41, b"new only"));
    let opts = assets_only(&[
        DiffKind::Export(Kind::Fonts),
        DiffKind::Export(Kind::BinaryData),
    ]);
    let forward = diff_swfs(&old, &new, &opts).unwrap();
    let reverse = diff_swfs(&new, &old, &opts).unwrap();
    assert!(forward.is_complete() && reverse.is_complete());
    assert_eq!(forward.summary, reverse.summary);
    assert_eq!(
        (
            forward.summary.added,
            forward.summary.removed,
            forward.summary.modified
        ),
        (1, 1, 2)
    );
    assert_eq!(forward.assets.len(), 4);
    assert_eq!(reverse.assets.len(), forward.assets.len());

    let change = |report, key| &asset(report, key).unwrap().change;
    for (a, b, key, id) in [
        (&forward, &reverse, "binaryData:41", 41),
        (&reverse, &forward, "binaryData:40", 40),
    ] {
        let AssetChange::Added {
            new_id,
            new_hash,
            new_bytes,
        } = change(a, key)
        else {
            panic!("expected added {key}: {a:#?}");
        };
        assert_eq!(*new_id, Some(id));
        assert_eq!(
            change(b, key),
            &AssetChange::Removed {
                old_id: *new_id,
                old_hash: new_hash.clone(),
                old_bytes: *new_bytes,
            }
        );
    }
    let AssetChange::Modified {
        old_id,
        new_id,
        old_hash,
        new_hash,
        old_bytes,
        new_bytes,
        details,
        text_hunks,
        image: _,
    } = change(&forward, "face")
    else {
        panic!("{forward:#?}");
    };
    assert_ne!(old_hash, new_hash);
    assert!(!details.is_empty());
    assert!(text_hunks.is_empty());
    assert_eq!(
        change(&reverse, "face"),
        &AssetChange::Modified {
            old_id: *new_id,
            new_id: *old_id,
            old_hash: new_hash.clone(),
            new_hash: old_hash.clone(),
            old_bytes: *new_bytes,
            new_bytes: *old_bytes,
            details: details
                .iter()
                .map(|detail| lumen::diff::FieldChange {
                    field: detail.field.clone(),
                    old: detail.new.clone(),
                    new: detail.old.clone(),
                })
                .collect(),
            text_hunks: Vec::new(),
            image: None,
        }
    );
    let AssetChange::IdShifted {
        old_id: 20,
        new_id: 21,
        hash,
    } = change(&forward, "shifted")
    else {
        panic!("{forward:#?}");
    };
    assert_eq!(
        change(&reverse, "shifted"),
        &AssetChange::IdShifted {
            old_id: 21,
            new_id: 20,
            hash: hash.clone()
        }
    );
}

fn symbol_class(entries: &[(u16, &str)]) -> Tag {
    let mut body = (entries.len() as u16).to_le_bytes().to_vec();
    for (id, name) in entries {
        body.extend(id.to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        body.push(0);
    }
    Tag::new(code::SYMBOL_CLASS, body)
}

fn lossless_bitmap_rgba(id: u16, pixel_xrgb: [u8; 4]) -> Tag {
    use std::io::Write;
    let mut body = id.to_le_bytes().to_vec();
    body.push(5); // 24/32-bit RGB
    body.extend(1u16.to_le_bytes());
    body.extend(1u16.to_le_bytes());
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&pixel_xrgb).unwrap();
    body.extend(encoder.finish().unwrap());
    Tag::new(code::DEFINE_BITS_LOSSLESS, body)
}

fn lossless_bitmap(id: u16) -> Tag {
    lossless_bitmap_rgba(id, [0, 0, 0, 0])
}

fn font2(id: u16, name: &str) -> Tag {
    let mut body = id.to_le_bytes().to_vec();
    body.push(0); // flags
    body.push(0); // language code
    body.push((name.len() + 1) as u8); // SWF length-prefixed string includes the NUL
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.extend(0u16.to_le_bytes()); // num_glyphs = 0
    Tag::new(code::DEFINE_FONT2, body)
}

fn solid_shape(id: u16) -> Tag {
    let mut w = lumen::io::Writer::new();
    w.u16(id);
    Rect {
        x_min: 0,
        x_max: 0,
        y_min: 0,
        y_max: 0,
    }
    .write(&mut w);
    w.u8(1); // FillStyleCount
    w.u8(0x00); // solid fill
    w.u8(0);
    w.u8(0);
    w.u8(0);
    w.u8(0); // LineStyleCount
    w.u8(0x10); // NumFillBits=1, NumLineBits=0
    w.u8(0x00); // EndShapeRecord
    Tag::new(code::DEFINE_SHAPE, w.data)
}

fn bitmap_shape(id: u16, bitmap_id: u16) -> Tag {
    let mut w = lumen::io::Writer::new();
    w.u16(id);
    Rect {
        x_min: 0,
        x_max: 0,
        y_min: 0,
        y_max: 0,
    }
    .write(&mut w);
    w.u8(1); // FillStyleCount
    w.u8(0x40); // repeating bitmap fill
    w.u16(bitmap_id);
    w.u8(0x00); // identity MATRIX
    w.u8(0); // LineStyleCount
    w.u8(0x10); // NumFillBits=1, NumLineBits=0
    w.u8(0x00); // EndShapeRecord
    Tag::new(code::DEFINE_SHAPE, w.data)
}

fn define_text(id: u16, font_id: u16) -> Tag {
    let mut w = lumen::io::Writer::new();
    w.u16(id);
    Rect {
        x_min: 0,
        x_max: 0,
        y_min: 0,
        y_max: 0,
    }
    .write(&mut w);
    w.u8(0x00); // identity MATRIX
    w.u8(0); // glyph_bits
    w.u8(0); // advance_bits
    w.u8(0x88); // TextRecordType=1 | HasFont=1
    w.u16(font_id);
    w.u16(240); // text_height
    w.u8(0); // glyph_count
    w.u8(0x00); // EndOfRecordsFlag
    Tag::new(code::DEFINE_TEXT, w.data)
}

fn define_button2(id: u16, char_id: u16) -> Tag {
    let mut w = lumen::io::Writer::new();
    w.u16(id);
    w.u8(0); // flags
    w.u16(0); // action_offset
    w.u8(0x01); // StateUp
    w.u16(char_id);
    w.u16(1); // place_depth
    w.u8(0x00); // identity MATRIX
    w.u8(0x00); // identity CXFORMWITHALPHA
    w.u8(0x00); // CharacterEndFlag
    Tag::new(code::DEFINE_BUTTON2, w.data)
}

#[test]
fn swf_meta_reports_file_attributes_script_limits_and_metadata() {
    let old = swf(
        10,
        vec![
            Tag::new(code::FILE_ATTRIBUTES, 0x08u32.to_le_bytes().to_vec()),
            Tag::new(code::SCRIPT_LIMITS, vec![100, 0, 15, 0]),
            Tag::new(code::METADATA, b"<rdf>old</rdf>\0".to_vec()),
        ],
    );
    let new = swf(
        10,
        vec![
            Tag::new(code::FILE_ATTRIBUTES, 0x09u32.to_le_bytes().to_vec()),
            Tag::new(code::SCRIPT_LIMITS, vec![200, 0, 30, 0]),
            Tag::new(code::METADATA, b"<rdf>new</rdf>\0".to_vec()),
        ],
    );
    let opts = DiffOptions {
        kinds: [DiffKind::Swf].into(),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(!report.swf.is_empty(), "{report:#?}");
    assert!(
        report
            .swf
            .iter()
            .any(|f| f.field == "file_attributes.use_network"
                && f.old == "false"
                && f.new == "true"),
        "{report:#?}"
    );
    assert!(
        report
            .swf
            .iter()
            .any(|f| f.field == "script_limits.max_recursion_depth"
                && f.old == "100"
                && f.new == "200"),
        "{report:#?}"
    );
    assert!(
        report
            .swf
            .iter()
            .any(|f| f.field == "script_limits.script_timeout_seconds"
                && f.old == "15"
                && f.new == "30"),
        "{report:#?}"
    );
    assert!(
        report.swf.iter().any(|f| f.field == "metadata"
            && f.old == "<rdf>old</rdf>"
            && f.new == "<rdf>new</rdf>"),
        "{report:#?}"
    );
}

#[test]
fn bindings_report_document_class_and_multi_class_symbol_class_changes() {
    let old = swf(
        10,
        vec![
            binary(10, b"asset-a"),
            binary(11, b"asset-b"),
            symbol_class(&[(0, "OldMain"), (10, "assets.A"), (11, "assets.B")]),
        ],
    );
    let new = swf(
        10,
        vec![
            binary(10, b"asset-a"),
            binary(12, b"asset-b"),
            binary(13, b"asset-c"),
            symbol_class(&[
                (0, "NewMain"),
                (10, "assets.A"),
                (12, "assets.B"),
                (13, "assets.C"),
            ]),
        ],
    );
    let opts = DiffOptions {
        kinds: [DiffKind::Bindings].into(),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(
        report.bindings.iter().any(|b| {
            b.kind == BindingKind::DocumentClass
                && b.name == "OldMain"
                && matches!(b.change, BindingChange::Removed { .. })
        }),
        "{report:#?}"
    );
    assert!(
        report.bindings.iter().any(|b| {
            b.kind == BindingKind::DocumentClass
                && b.name == "NewMain"
                && matches!(b.change, BindingChange::Added { .. })
        }),
        "{report:#?}"
    );
    assert!(
        !report.bindings.iter().any(|b| b.name == "assets.A"),
        "{report:#?}"
    );
    // assets.B moved from id 11 to id 12 together with binary(11)->binary(12), so IdMap suppresses it.
    assert!(
        !report.bindings.iter().any(|b| b.name == "assets.B"),
        "{report:#?}"
    );
    assert!(
        report.bindings.iter().any(|b| {
            b.kind == BindingKind::SymbolClass
                && b.name == "assets.C"
                && matches!(b.change, BindingChange::Added { .. })
        }),
        "{report:#?}"
    );

    // Reassigning an existing SymbolClass name to a different asset reports BindingChange::Modified.
    let reassigned = swf(
        10,
        vec![
            binary(10, b"asset-a"),
            binary(11, b"asset-b"),
            symbol_class(&[(0, "OldMain"), (10, "assets.A"), (10, "assets.B")]),
        ],
    );
    let mod_report = diff_swfs(&old, &reassigned, &opts).unwrap();
    assert!(
        mod_report.bindings.iter().any(|b| {
            b.kind == BindingKind::SymbolClass
                && b.name == "assets.B"
                && matches!(b.change, BindingChange::Modified { .. })
        }),
        "{mod_report:#?}"
    );
}

#[test]
fn a_reused_raw_id_with_a_different_asset_reports_a_binding_rebind() {
    // Raw id 5 names a different asset on each side. The canonical pairing resolves neither
    // side — `binary(5)` and `solid_shape(5)` cannot pair because the kinds and payloads
    // differ — but the asset kinds still prove the identity behind the id changed. The rebind
    // is semantic, so it is reported under the default options as well as a Bindings-only run,
    // and both targets print `id:5`, so each label names the kind that distinguishes them.
    let old = swf(10, vec![binary(5, b"asset-a"), symbol_class(&[(5, "com.Foo")])]);
    let new = swf(10, vec![solid_shape(5), symbol_class(&[(5, "com.Foo")])]);
    let bindings_only = DiffOptions {
        kinds: [DiffKind::Bindings].into(),
        ..Default::default()
    };
    for opts in [
        DiffOptions::default(),
        DiffOptions {
            show_non_semantic: true,
            ..DiffOptions::default()
        },
        bindings_only,
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        let Some(binding) = report
            .bindings
            .iter()
            .find(|b| b.kind == BindingKind::SymbolClass && b.name == "com.Foo")
        else {
            panic!("the reused raw id must still be reported as a rebind: {report:#?}");
        };
        let BindingChange::Modified {
            old_target,
            new_target,
        } = &binding.change
        else {
            panic!("a rebind at an unchanged raw id is a Modified: {report:#?}");
        };
        assert_eq!(old_target, "id:5 (binaryData)", "{report:#?}");
        assert_eq!(new_target, "id:5 (shapes)", "{report:#?}");
    }

    // The asset replacement itself stays reported by the asset diff in the default run.
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    assert!(
        report.assets.iter().any(|a| a.kind == Kind::BinaryData
            && a.key == "com.Foo"
            && matches!(a.change, AssetChange::Removed { .. })),
        "the removed binary must still be reported: {report:#?}"
    );
    assert!(
        report.assets.iter().any(|a| a.kind == Kind::Shapes
            && a.key == "com.Foo"
            && matches!(a.change, AssetChange::Added { .. })),
        "the added shape must still be reported: {report:#?}"
    );
}

#[test]
fn a_renumbered_asset_keeps_the_binding_silent_unless_non_semantic() {
    // The same binary and the same symbol name moved from id 5 to id 6. The canonical pairing
    // proves the identity did not change, so the binding must stay silent by default and only
    // surface as a non-semantic id move when asked for.
    let old = swf(10, vec![binary(5, b"payload"), symbol_class(&[(5, "com.Foo")])]);
    let new = swf(10, vec![binary(6, b"payload"), symbol_class(&[(6, "com.Foo")])]);
    let bindings_only = |show_non_semantic: bool| DiffOptions {
        kinds: [DiffKind::Bindings].into(),
        show_non_semantic,
        ..Default::default()
    };
    for opts in [
        DiffOptions::default(),
        bindings_only(false),
        DiffOptions {
            show_non_semantic: true,
            ..Default::default()
        },
        bindings_only(true),
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        let binding = report
            .bindings
            .iter()
            .find(|b| b.kind == BindingKind::SymbolClass && b.name == "com.Foo");
        if opts.show_non_semantic {
            let Some(binding) = binding else {
                panic!("a pure renumbering is visible with show_non_semantic: {report:#?}");
            };
            assert_eq!(
                binding.change,
                BindingChange::Modified {
                    old_target: "id:5".into(),
                    new_target: "id:6".into(),
                },
                "{report:#?}"
            );
        } else {
            assert!(
                binding.is_none(),
                "a pure renumbering must stay silent by default: {report:#?}"
            );
        }
    }
}

#[test]
fn a_reused_raw_id_with_one_paired_side_reports_the_rebind() {
    // Old id 5 is asset A, which pairs with new id 6. The new file defines asset B at id 5.
    // Both sides have a definition at raw id 5, but only the old side is paired; the A pair
    // living at new id 6 is what proves id 5 now names a different asset. This must report
    // even with only bindings requested, because the asset diff is not part of that report.
    let old = swf(
        10,
        vec![
            binary(5, b"a"),
            export_name(5, "A"),
            symbol_class(&[(5, "Logo")]),
        ],
    );
    let new = swf(
        10,
        vec![
            binary(6, b"a"),
            export_name(6, "A"),
            binary(5, b"b"),
            export_name(5, "B"),
            symbol_class(&[(5, "Logo")]),
        ],
    );
    let opts = DiffOptions {
        kinds: [DiffKind::Bindings].into(),
        ..Default::default()
    };
    let directions = [
        (&old, &new, "id:5 (asset #", "id:5 (unresolved)"),
        (&new, &old, "id:5 (unresolved)", "id:5 (asset #"),
    ];
    for (a, b, old_label, new_label) in directions {
        let report = diff_swfs(a, b, &opts).unwrap();
        let binding = report
            .bindings
            .iter()
            .find(|b| b.kind == BindingKind::SymbolClass && b.name == "Logo")
            .unwrap_or_else(|| panic!("{report:#?}"));
        let BindingChange::Modified {
            old_target,
            new_target,
        } = &binding.change
        else {
            panic!("a one-sided pairing is still rebinding evidence: {report:#?}");
        };
        assert!(old_target.starts_with(old_label), "{report:#?}");
        assert!(new_target.starts_with(new_label), "{report:#?}");
        assert_ne!(old_target, new_target, "{report:#?}");
    }
}

#[test]
fn an_unresolved_same_raw_id_stays_silent() {
    // Raw id 5 is a dangling reference: no definition exists on either side, so neither the
    // pairing nor the asset index can prove the identity changed. The unchanged raw id must
    // stay silent instead of inventing an `id:5 -> id:5` rebind.
    let file = || swf(10, vec![binary(1, b"keep"), symbol_class(&[(5, "com.Foo")])]);
    let (old, new) = (file(), file());
    for opts in [
        DiffOptions::default(),
        DiffOptions {
            kinds: [DiffKind::Bindings].into(),
            ..Default::default()
        },
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert!(
            !report
                .bindings
                .iter()
                .any(|b| b.kind == BindingKind::SymbolClass && b.name == "com.Foo"),
            "unresolved identity is not a rebind: {report:#?}"
        );
    }
}

#[test]
fn duplicate_same_raw_target_entries_collapse_to_one_binding() {
    // One name listing the same character id twice collapses in collection. A renumbering then
    // still has exactly one target on each side, so it produces one line, not a duplicate pair.
    let old = swf(
        10,
        vec![binary(5, b"p"), symbol_class(&[(5, "com.Foo"), (5, "com.Foo")])],
    );
    let new = swf(
        10,
        vec![binary(6, b"p"), symbol_class(&[(6, "com.Foo"), (6, "com.Foo")])],
    );
    let report = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            kinds: [DiffKind::Bindings].into(),
            show_non_semantic: true,
            ..Default::default()
        },
    )
    .unwrap();
    let bindings: Vec<_> = report
        .bindings
        .iter()
        .filter(|b| b.kind == BindingKind::SymbolClass && b.name == "com.Foo")
        .collect();
    assert_eq!(bindings.len(), 1, "{report:#?}");
    assert_eq!(
        bindings[0].change,
        BindingChange::Modified {
            old_target: "id:5".into(),
            new_target: "id:6".into(),
        },
        "{report:#?}"
    );

    let silent = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            kinds: [DiffKind::Bindings].into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !silent.bindings.iter().any(|b| b.name == "com.Foo"),
        "duplicates must not turn a pure renumbering semantic: {silent:#?}"
    );
}

#[test]
fn a_reused_raw_id_does_not_steal_the_renumbered_target() {
    // The old binding points at id 5, where asset A was paired with new id 6. The new file
    // binds both id 5 (asset B) and id 6 (asset A). Matching the raw id 5 first would hide the
    // A renumbering and report the wrong side; canonical identity must win, leaving B as the
    // added target.
    let old = swf(
        10,
        vec![
            binary(5, b"a"),
            export_name(5, "A"),
            binary(7, b"b"),
            export_name(7, "B"),
            symbol_class(&[(5, "Logo")]),
        ],
    );
    let new = swf(
        10,
        vec![
            binary(5, b"b"),
            export_name(5, "B"),
            binary(6, b"a"),
            export_name(6, "A"),
            symbol_class(&[(5, "Logo"), (6, "Logo")]),
        ],
    );
    let bindings_only = |show_non_semantic: bool| DiffOptions {
        kinds: [DiffKind::Bindings].into(),
        show_non_semantic,
        ..Default::default()
    };
    for opts in [DiffOptions::default(), bindings_only(false)] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        let logo: Vec<_> = report.bindings.iter().filter(|b| b.name == "Logo").collect();
        assert_eq!(logo.len(), 1, "{report:#?}");
        assert_eq!(logo[0].change, BindingChange::Added { target: "id:5".into() }, "{report:#?}");
    }

    let report = diff_swfs(&old, &new, &bindings_only(true)).unwrap();
    let logo: Vec<_> = report.bindings.iter().filter(|b| b.name == "Logo").collect();
    assert_eq!(logo.len(), 2, "{report:#?}");
    assert!(
        logo.iter().any(|b| b.change
            == BindingChange::Modified {
                old_target: "id:5".into(),
                new_target: "id:6".into(),
            }),
        "the canonical renumbering must still be visible with show_non_semantic: {report:#?}"
    );
    assert!(
        logo.iter().any(|b| b.change == BindingChange::Added { target: "id:5".into() }),
        "{report:#?}"
    );
}

#[test]
fn composite_asset_child_id_shifts_are_suppressed_by_id_map() {
    let old = swf(
        10,
        vec![
            lossless_bitmap(10),
            font2(20, "TestFont"),
            solid_shape(30),
            bitmap_shape(101, 10),
            define_text(102, 20),
            define_button2(103, 30),
        ],
    );
    let new = swf(
        10,
        vec![
            lossless_bitmap(110),
            font2(120, "TestFont"),
            solid_shape(130),
            bitmap_shape(101, 110),
            define_text(102, 120),
            define_button2(103, 130),
        ],
    );
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    assert!(
        !report.has_differences(),
        "child id shifts inside DefineShape/DefineText/DefineButton2 must be suppressed: {report:#?}"
    );
    assert_eq!(report.summary.non_semantic_suppressed, 3, "{report:#?}");
}

#[test]
fn free_character_and_sound_stream_head_diff_cleanly() {
    let old_fc = swf(
        10,
        vec![
            binary(1, b"a"),
            binary(2, b"b"),
            Tag::new(code::FREE_CHARACTER, 1u16.to_le_bytes().to_vec()),
        ],
    );
    let new_fc = swf(
        10,
        vec![
            binary(1, b"a"),
            binary(2, b"b"),
            Tag::new(code::FREE_CHARACTER, 2u16.to_le_bytes().to_vec()),
        ],
    );
    let fc_report = diff_swfs(&old_fc, &new_fc, &DiffOptions::default()).unwrap();
    assert_eq!(fc_report.assets.len(), 1, "{fc_report:#?}");
    assert_eq!(fc_report.assets[0].key, "frames:root");
    assert_eq!(fc_report.summary.modified, 1);

    let old_sh = swf(
        10,
        vec![Tag::new(code::SOUND_STREAM_HEAD, vec![0, 0, 0, 0, 0, 0])],
    );
    let new_sh = swf(
        10,
        vec![Tag::new(code::SOUND_STREAM_HEAD, vec![0, 1, 0, 0, 0, 0])],
    );
    let sh_report = diff_swfs(&old_sh, &new_sh, &DiffOptions::default()).unwrap();
    assert_eq!(
        sh_report.assets.len(),
        1,
        "SoundStreamHead must not be double-reported: {sh_report:#?}"
    );
    assert_eq!(sh_report.summary.modified, 1, "{sh_report:#?}");
}

// ---------------------------------------------------------------------------
// Stage-3 fixpoint, unpaired reference domains, and same-id removal/addition gates.
// ---------------------------------------------------------------------------

fn nested_sprite(id: u16, child: u16) -> Tag {
    // A sprite whose timeline places another sprite (depth 1), shows one frame and ends.
    sprite(
        id,
        vec![
            place2(1, child),
            Tag::new(code::SHOW_FRAME, vec![]),
            Tag::new(code::END, vec![]),
        ],
    )
}

#[test]
fn nested_unnamed_sprite_chains_pair_without_false_changes() {
    // Three sprite levels, all unnamed and all renumbered in lockstep: pairing the outer
    // levels depends on the canonical ids of the inner levels, so this needs the stage-3
    // fixpoint to stay clean. Frames-only comparison: nothing else may influence the result.
    let layer = |outer: u16, mid: u16, leaf: u16| {
        swf(
            10,
            vec![
                binary(leaf, b"leaf"),
                nested_sprite(mid, leaf),
                nested_sprite(outer, mid),
                place2(1, outer),
                Tag::new(code::SHOW_FRAME, vec![]),
            ],
        )
    };
    let old = layer(100, 20, 2);
    let new = layer(300, 200, 30);
    let report = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            kinds: [
                DiffKind::Export(Kind::Frames),
                DiffKind::Export(Kind::Sprites),
            ]
            .into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !report.has_differences(),
        "a synchronized renumbering of a nested sprite chain is silent by default: {report:#?}"
    );
    // With show_non_semantic the renumbering surfaces as IdShifted entries only.
    let opts = assets_only(&[
        DiffKind::Export(Kind::Frames),
        DiffKind::Export(Kind::Sprites),
    ]);
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(
        report
            .assets
            .iter()
            .all(|a| matches!(a.change, AssetChange::IdShifted { .. })),
        "only non-semantic shifts, no real changes: {report:#?}"
    );
    assert_eq!(report.assets.len(), 2, "{report:#?}");
    assert!(
        !report.assets.iter().any(|a| a.kind == Kind::Frames),
        "{report:#?}"
    );

    // Editing the leaf payload while keeping its export name stable: the leaf pairs across
    // the id move, exactly one Modified on the leaf, every enclosing sprite timeline clean.
    let edited = |leaf_id: u16, leaf_bytes: &[u8]| {
        let mut tags = vec![
            binary(leaf_id, leaf_bytes),
            nested_sprite(200, leaf_id),
            nested_sprite(300, 200),
            place2(1, 300),
            Tag::new(code::SHOW_FRAME, vec![]),
        ];
        tags.push(export_name(leaf_id, "leaf"));
        swf(10, tags)
    };
    let mut base_tags = vec![
        binary(2, b"leaf"),
        nested_sprite(20, 2),
        nested_sprite(100, 20),
        place2(1, 100),
        Tag::new(code::SHOW_FRAME, vec![]),
    ];
    base_tags.push(export_name(2, "leaf"));
    let old = swf(10, base_tags);
    let new = edited(30, b"edited leaf");
    // Without non-semantic detail the renumbered enclosing sprites are suppressed and the only
    // visible asset change is the edited leaf; the nested timelines stay clean.
    let plain = DiffOptions {
        kinds: [
            DiffKind::Export(Kind::Frames),
            DiffKind::Export(Kind::Sprites),
            DiffKind::Export(Kind::BinaryData),
        ]
        .into(),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &plain).unwrap();
    let changed: Vec<_> = report
        .assets
        .iter()
        .filter(|a| a.kind != Kind::Frames)
        .map(|a| (a.kind, a.key.as_str()))
        .collect();
    assert_eq!(changed, [(Kind::BinaryData, "leaf")], "{report:#?}");
    assert!(
        !report.assets.iter().any(|a| a.kind == Kind::Frames),
        "the nested timelines must stay clean: {report:#?}"
    );
    // With non-semantic detail the sprites surface as IdShifted only — never as Modified.
    let opts = assets_only(&[
        DiffKind::Export(Kind::Frames),
        DiffKind::Export(Kind::Sprites),
        DiffKind::Export(Kind::BinaryData),
    ]);
    let report = diff_swfs(&old, &new, &opts).unwrap();
    let sprites: Vec<_> = report
        .assets
        .iter()
        .filter(|a| a.kind == Kind::Sprites)
        .collect();
    assert_eq!(
        sprites.len(),
        2,
        "both enclosing anonymous sprites must surface when non-semantic detail is shown: {report:#?}"
    );
    let mut shifted: Vec<(u16, u16)> = sprites
        .iter()
        .map(|sprite| match sprite.change {
            AssetChange::IdShifted { old_id, new_id, .. } => (old_id, new_id),
            ref other => panic!(
                "a renumbered sprite with an unchanged timeline is non-semantic, got {other:?}: {report:#?}"
            ),
        })
        .collect();
    shifted.sort_unstable();
    assert_eq!(shifted, [(20, 200), (100, 300)], "{report:#?}");
    let modified_entries: Vec<_> = report
        .assets
        .iter()
        .filter(|a| matches!(a.change, AssetChange::Modified { .. }))
        .collect();
    assert_eq!(modified_entries.len(), 1, "only the edited leaf is Modified: {report:#?}");
    assert_eq!(modified_entries[0].kind, Kind::BinaryData, "{report:#?}");
    assert_eq!(modified_entries[0].key, "leaf", "{report:#?}");
}

fn button_sound(button: u16, children: [u16; 4]) -> Tag {
    let mut body = button.to_le_bytes().to_vec();
    for id in children {
        body.extend(id.to_le_bytes());
        if id != 0 {
            body.push(0); // SoundInfo without optional fields
        }
    }
    Tag::new(code::DEFINE_BUTTON_SOUND, body)
}

fn one_sample_sound(id: u16, sample: i16) -> Tag {
    let mut body = id.to_le_bytes().to_vec();
    body.push(0x32); // little-endian, 16-bit mono PCM
    body.extend(1u32.to_le_bytes());
    body.extend(sample.to_le_bytes());
    Tag::new(code::DEFINE_SOUND, body)
}

#[test]
fn same_id_removal_and_addition_changes_every_composite_reference() {
    let movie = |replaced: bool| {
        let side = if replaced { "new" } else { "old" };
        let mut bitmap = lossless_bitmap(40);
        if replaced {
            bitmap.code = code::DEFINE_BITS_LOSSLESS2;
        }
        let child = if replaced {
            bitmap_shape(41, 40)
        } else {
            solid_shape(41)
        };
        let mut tags = vec![
            bitmap,
            child,
            font2(42, side),
            one_sample_sound(43, if replaced { 512 } else { 256 }),
            solid_shape(50),
            bitmap_shape(10, 40),
            define_button2(20, 41),
            define_text(21, 42),
            define_button2(30, 50),
            button_sound(30, [43, 0, 0, 0]),
            export_name(10, "parent.shape"),
            export_name(20, "parent.button"),
            export_name(21, "parent.text"),
            export_name(30, "parent.noise"),
        ];
        for (id, kind) in [(40, "bitmap"), (41, "shape"), (42, "font"), (43, "sound")] {
            tags.push(export_name(id, &format!("{side}.{kind}")));
        }
        swf(10, tags)
    };
    let old = movie(false);
    let new = movie(true);
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    for key in [
        "parent.shape",
        "parent.button",
        "parent.text",
        "parent.noise",
    ] {
        let changes: Vec<_> = report.assets.iter().filter(|a| a.key == key).collect();
        assert_eq!(changes.len(), 1, "{key}: {report:#?}");
        assert!(
            matches!(changes[0].change, AssetChange::Modified { .. }),
            "{key}: {report:#?}"
        );
    }
    for kind in ["bitmap", "shape", "font", "sound"] {
        assert!(
            matches!(
                asset(&report, &format!("old.{kind}")).map(|a| &a.change),
                Some(AssetChange::Removed { .. })
            ),
            "{report:#?}"
        );
        assert!(
            matches!(
                asset(&report, &format!("new.{kind}")).map(|a| &a.change),
                Some(AssetChange::Added { .. })
            ),
            "{report:#?}"
        );
    }
}

#[test]
fn define_button_sound_follows_renumbered_sound_and_stays_a_non_semantic_shift() {
    let make = |b: u16, s1: u16, s2: u16, sh: u16| {
        swf(
            10,
            vec![
                solid_shape(sh),
                one_sample_sound(s1, 100),
                one_sample_sound(s2, 200),
                define_button2(b, sh),
                button_sound(b, [s1, 0, 0, 0]),
                button_sound(b, [s2, 0, 0, 0]),
                export_name(b, "noisy"),
            ],
        )
    };
    let old = make(5, 6, 7, 8);
    let new = make(15, 17, 16, 18);
    let opts = assets_only(&[
        DiffKind::Export(Kind::Buttons),
        DiffKind::Export(Kind::Sounds),
    ]);
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    let noisy = asset(&report, "noisy").expect("button paired by export name");
    assert!(
        matches!(
            noisy.change,
            AssetChange::IdShifted {
                old_id: 5,
                new_id: 15,
                ..
            }
        ),
        "{report:#?}"
    );
    assert_eq!(report.assets.len(), 3, "{report:#?}");
    assert!(
        report
            .assets
            .iter()
            .all(|a| matches!(a.change, AssetChange::IdShifted { .. })),
        "{report:#?}"
    );
    let plain = DiffOptions {
        show_non_semantic: false,
        ..opts
    };
    let report = diff_swfs(&old, &new, &plain).unwrap();
    assert!(report.assets.is_empty(), "{report:#?}");
    assert_eq!(report.summary.non_semantic_suppressed, 3, "{report:#?}");
}

/// A DefineButtonSound whose SoundInfo carries an explicit loop count. The slots are the same
/// shape as [`button_sound`], but the skipped SoundInfo bytes differ between the two sides.
fn button_sound_with_loop(button: u16, sounds: [u16; 4], loops: [Option<u16>; 4]) -> Tag {
    let mut body = button.to_le_bytes().to_vec();
    for (id, count) in sounds.into_iter().zip(loops) {
        body.extend(id.to_le_bytes());
        if id != 0 {
            match count {
                Some(count) => {
                    body.push(0x04);
                    body.extend(count.to_le_bytes());
                }
                None => body.push(0),
            }
        }
    }
    Tag::new(code::DEFINE_BUTTON_SOUND, body)
}

fn multi_sound_button(
    button: u16,
    shape_id: u16,
    sounds: [u16; 2],
    companions: Vec<Tag>,
) -> Swf {
    let mut tags = vec![
        solid_shape(shape_id),
        one_sample_sound(sounds[0], 100),
        one_sample_sound(sounds[1], 200),
        define_button2(button, shape_id),
    ];
    tags.extend(companions);
    tags.push(export_name(button, "noisy"));
    swf(10, tags)
}

/// Several DefineButtonSound companions fold into a button as a normalized multiset: swapping
/// tag order and moving every referenced file id in sync leaves the button hash equal. Distinct
/// normalized digests decide the order, not the raw sound ids in the payload.
#[test]
fn button_sound_companions_normalize_across_reorder_and_renumbering() {
    let old = multi_sound_button(
        5,
        8,
        [6, 7],
        vec![
            button_sound(5, [6, 7, 0, 0]),
            button_sound(5, [7, 0, 0, 0]),
        ],
    );
    let new = multi_sound_button(
        15,
        18,
        [17, 16],
        vec![
            button_sound(15, [16, 0, 0, 0]),
            button_sound(15, [17, 16, 0, 0]),
        ],
    );
    let opts = assets_only(&[
        DiffKind::Export(Kind::Buttons),
        DiffKind::Export(Kind::Sounds),
    ]);
    let forward = diff_swfs(&old, &new, &opts).unwrap();
    let reverse = diff_swfs(&new, &old, &opts).unwrap();
    assert!(forward.warnings.is_empty(), "{forward:#?}");
    assert_eq!(forward.assets.len(), 3, "{forward:#?}");
    assert!(
        forward
            .assets
            .iter()
            .all(|a| matches!(a.change, AssetChange::IdShifted { .. })),
        "{forward:#?}"
    );
    let AssetChange::IdShifted {
        old_id: 5,
        new_id: 15,
        hash: forward_hash,
    } = &asset(&forward, "noisy").expect("button paired by export name").change
    else {
        unreachable!("expected the button to shift as one non-semantic pair: {forward:#?}");
    };
    assert_eq!(reverse.summary, forward.summary, "{forward:#?}");
    let AssetChange::IdShifted {
        old_id: 15,
        new_id: 5,
        hash: reverse_hash,
    } = &asset(&reverse, "noisy").expect("button paired by export name").change
    else {
        unreachable!("reverse must report the same moved button: {reverse:#?}");
    };
    assert_eq!(forward_hash, reverse_hash, "{forward:#?}");
    assert_eq!(reverse_hash, forward_hash, "{reverse:#?}");

    let plain = DiffOptions {
        show_non_semantic: false,
        ..opts
    };
    assert_eq!(diff_swfs(&old, &new, &plain).unwrap().summary.non_semantic_suppressed, 3);
}

/// Two identical DefineButtonSound companions on the same button share one normalized digest, so
/// the raw payload tie-break has nothing to order. Renumbering changes those raw bytes anyway;
/// the hash must still match and the button must remain an IdShifted no-op.
#[test]
fn button_sound_companions_duplicate_equal_digest_raw_tie_break() {
    let old = multi_sound_button(
        5,
        8,
        [6, 7],
        vec![
            button_sound(5, [6, 0, 0, 0]),
            button_sound(5, [6, 0, 0, 0]),
        ],
    );
    let new = multi_sound_button(
        15,
        18,
        [17, 16],
        vec![
            button_sound(15, [17, 0, 0, 0]),
            button_sound(15, [17, 0, 0, 0]),
        ],
    );
    let opts = assets_only(&[
        DiffKind::Export(Kind::Buttons),
        DiffKind::Export(Kind::Sounds),
    ]);
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    assert_eq!(report.assets.len(), 3, "{report:#?}");
    assert!(
        report
            .assets
            .iter()
            .all(|a| matches!(a.change, AssetChange::IdShifted { .. })),
        "{report:#?}"
    );
    let AssetChange::IdShifted {
        old_id: 5,
        new_id: 15,
        ..
    } = &asset(&report, "noisy").expect("button paired by export name").change
    else {
        unreachable!("duplicate sound companions must not make the button Modified: {report:#?}");
    };
}

/// Normalization must not hide real companion edits: swapping which sound occupies which button
/// state, changing SoundInfo bytes the slot parser skips, and adding another companion all change
/// the button's identity hash.
#[test]
fn button_sound_companions_effective_changes_are_reported() {
    let opts = assets_only(&[DiffKind::Export(Kind::Buttons)]);
    let old = multi_sound_button(
        5,
        8,
        [6, 7],
        vec![
            button_sound(5, [6, 7, 0, 0]),
            button_sound(5, [7, 0, 0, 0]),
        ],
    );
    let unchanged = multi_sound_button(
        5,
        8,
        [6, 7],
        vec![
            button_sound(5, [6, 7, 0, 0]),
            button_sound(5, [7, 0, 0, 0]),
        ],
    );
    assert!(diff_swfs(&old, &unchanged, &opts).unwrap().assets.is_empty());

    let edits = [
        multi_sound_button(
            5,
            8,
            [6, 7],
            vec![
                button_sound(5, [7, 6, 0, 0]),
                button_sound(5, [7, 0, 0, 0]),
            ],
        ),
        multi_sound_button(
            5,
            8,
            [6, 7],
            vec![
                button_sound_with_loop(5, [6, 7, 0, 0], [Some(1), None, None, None]),
                button_sound(5, [7, 0, 0, 0]),
            ],
        ),
        multi_sound_button(
            5,
            8,
            [6, 7],
            vec![
                button_sound(5, [6, 7, 0, 0]),
                button_sound(5, [7, 0, 0, 0]),
                button_sound(5, [6, 0, 0, 0]),
            ],
        ),
    ];
    let looped_new = multi_sound_button(
        5,
        8,
        [6, 7],
        vec![
            button_sound_with_loop(5, [6, 7, 0, 0], [Some(2), None, None, None]),
            button_sound(5, [7, 0, 0, 0]),
        ],
    );
    for (index, edited) in edits.iter().enumerate() {
        let report = diff_swfs(&old, edited, &opts).unwrap();
        assert!(report.warnings.is_empty(), "edit {index}: {report:#?}");
        let AssetChange::Modified {
            old_hash,
            new_hash,
            ..
        } = &asset(&report, "noisy").expect("the edited companion surfaces on the button").change
        else {
            panic!("edit {index} must report the button Modified: {report:#?}");
        };
        assert_ne!(old_hash, new_hash, "edit {index}: {report:#?}");
    }
    let report = diff_swfs(&edits[1], &looped_new, &opts).unwrap();
    let AssetChange::Modified {
        old_hash,
        new_hash,
        ..
    } = &asset(&report, "noisy").expect("the SoundInfo loop edit surfaces").change
    else {
        panic!("changing only SoundInfo bytes must report the button Modified: {report:#?}");
    };
    assert_ne!(old_hash, new_hash, "{report:#?}");
}

#[test]
fn self_comparison_of_composite_and_dangling_references_reports_nothing() {
    // Every reference domain must be self-consistent: paired children, unpaired-on-both-sides
    // dangling ids, and companion slot streams all hash equal when a movie is diffed against
    // itself. Any domain asymmetry would show up as a phantom Modified here.
    let dangling_place = || {
        let mut body = vec![0x02];
        body.extend(9u16.to_le_bytes()); // depth
        body.extend(77u16.to_le_bytes()); // character id with no definition anywhere
        Tag::new(code::PLACE_OBJECT2, body)
    };
    let movie = |shape_child: u16, text_font: u16| {
        let mut tags = vec![
            solid_shape(shape_child),
            lossless_bitmap(31),
            font2(20, "F"),
            define_text(12, text_font),
            define_button2(11, shape_child),
            bitmap_shape(10, 31),
            dangling_place(),
            Tag::new(code::SHOW_FRAME, vec![]),
        ];
        tags.push(export_name(10, "shape"));
        tags.push(export_name(11, "button"));
        tags.push(export_name(12, "text"));
        swf(10, tags)
    };
    let x = movie(30, 20);
    for opts in [
        DiffOptions::default(),
        DiffOptions {
            show_non_semantic: true,
            ..Default::default()
        },
    ] {
        let report = diff_swfs(&x, &x, &opts).unwrap();
        assert!(
            !report.has_differences(),
            "self-comparison with dangling and composite references must be silent: {report:#?}"
        );
        assert_eq!(report.summary.non_semantic_suppressed, 0, "{report:#?}");
        assert!(report.warnings.is_empty(), "{report:#?}");
    }
}

#[test]
fn dangling_reference_disambiguation_never_breaks_the_timeline_gate() {
    // The same raw id is dangling on one side and a live paired asset on the other: the
    // frames timeline must report exactly one Modified (its reference genuinely moved from a
    // deleted character to a live one) — and when both sides are dangling on the same id, the
    // timelines must stay equal.
    let dangling = |id: u16| {
        let mut body = vec![0x02];
        body.extend(1u16.to_le_bytes());
        body.extend(id.to_le_bytes());
        Tag::new(code::PLACE_OBJECT2, body)
    };
    let old = swf(10, vec![binary(2, b"live"), dangling(9)]);
    let both_dangling = swf(10, vec![binary(2, b"live"), dangling(9)]);
    let opts = assets_only(&[DiffKind::Export(Kind::Frames)]);
    let report = diff_swfs(&old, &both_dangling, &opts).unwrap();
    assert!(
        !report.assets.iter().any(|a| a.kind == Kind::Frames),
        "identical dangling references on both sides are not a timeline change: {report:#?}"
    );

    // New side defines the previously dangling id 9: the timeline now differs.
    let new = swf(
        10,
        vec![binary(2, b"live"), binary(9, b"appeared"), dangling(9)],
    );
    let report = diff_swfs(&old, &new, &opts).unwrap();
    let frames: Vec<_> = report
        .assets
        .iter()
        .filter(|a| a.kind == Kind::Frames)
        .map(|a| &a.change)
        .collect();
    assert_eq!(frames.len(), 1, "{report:#?}");
    assert!(
        matches!(frames[0], AssetChange::Modified { .. }),
        "a dangling reference becoming a live one is a real timeline change: {report:#?}"
    );
}

// ---------------------------------------------------------------------------
// P1-5: an anonymous asset that gains a symbol/export name keeps its identity.
// ---------------------------------------------------------------------------

/// Parent sprite `5` places a child sprite whose character id is `child_id`, and the child
/// places the leaf binary `3`. `named` adds the `SymbolClass` and `ExportAssets` entries that
/// give the child a key on one side only; the child's bytes never change.
fn rekey_fixture(child_id: u16, named: bool) -> Swf {
    let child = sprite(
        child_id,
        vec![
            place2(1, 3),
            Tag::new(code::SHOW_FRAME, vec![]),
            Tag::new(code::END, vec![]),
        ],
    );
    let mut tags = vec![binary(3, b"leaf"), child, placed_sprite(5, 1, child_id)];
    if named {
        let mut symbol = export_name(child_id, "assets.Child");
        symbol.code = code::SYMBOL_CLASS;
        tags.push(symbol);
        tags.push(export_name(child_id, "assets.Child"));
    }
    swf(10, tags)
}

/// The real regression: an asset that is anonymous on the old side and carries a symbol name
/// on the new side, with identical bytes and an identical character id, used to be reported as
/// a `Removed` + `Added` pair. Because the two halves then never shared a `CanonicalId`, every
/// parent sprite that referenced the asset hashed differently per side and surfaced as a false
/// `Modified` timeline. One `Renamed` must replace the pair, and `sprites:5` must vanish.
#[test]
fn anonymous_sprite_that_gains_a_symbol_name_is_one_rename() {
    let old = rekey_fixture(7, false);
    let new = rekey_fixture(7, true);
    let opts = assets_only(&[DiffKind::Export(Kind::Sprites)]);
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    assert_eq!(
        report.assets.len(),
        1,
        "the parent timeline must not turn into a second entry: {report:#?}"
    );
    assert!(
        asset(&report, "sprites:5").is_none(),
        "a parent of a renamed child must not be reported as Modified: {report:#?}"
    );
    assert_eq!(report.assets[0].kind, Kind::Sprites);
    let AssetChange::Renamed {
        old_key,
        new_key,
        old_id,
        new_id,
        hash,
        bytes,
    } = &report.assets[0].change
    else {
        unreachable!("expected exactly one rename: {report:#?}");
    };
    assert_eq!(old_key.as_str(), "sprites:7");
    assert_eq!(new_key.as_str(), "assets.Child");
    assert_eq!((*old_id, *new_id), (Some(7), Some(7)));
    assert_eq!(
        hash.len(),
        64,
        "the full blake3 digest is kept on the entry: {hash}"
    );
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{hash}");
    assert!(*bytes > 0);
    assert_eq!(
        (
            report.summary.renamed,
            report.summary.added,
            report.summary.removed,
            report.summary.modified
        ),
        (1, 0, 0, 0),
        "{report:#?}"
    );

    // Symmetry: the reverse run reports the same single rename with the keys swapped.
    let reverse = diff_swfs(&new, &old, &opts).unwrap();
    assert_eq!(reverse.summary, report.summary, "{reverse:#?}");
    assert_eq!(reverse.assets.len(), 1, "{reverse:#?}");
    assert!(asset(&reverse, "sprites:5").is_none(), "{reverse:#?}");
    let AssetChange::Renamed {
        old_key: rev_old,
        new_key: rev_new,
        old_id: rev_old_id,
        new_id: rev_new_id,
        hash: rev_hash,
        bytes: rev_bytes,
    } = &reverse.assets[0].change
    else {
        unreachable!("expected exactly one rename: {reverse:#?}");
    };
    assert_eq!(
        (rev_old.as_str(), rev_new.as_str()),
        ("assets.Child", "sprites:7")
    );
    assert_eq!((*rev_old_id, *rev_new_id), (Some(7), Some(7)));
    assert_eq!(
        (rev_hash, rev_bytes),
        (hash, bytes),
        "the payload is identical both ways"
    );
}

/// A rename that also moved the character id keeps the same shape, and the rendered line spells
/// both ids out (`id 7 -> 70`) while a same-id rename keeps the single `id 7`.
#[test]
fn renamed_sprite_that_also_moved_its_id_stays_one_rename() {
    let old = rekey_fixture(7, false);
    let new = rekey_fixture(70, true);
    let opts = assets_only(&[DiffKind::Export(Kind::Sprites)]);
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert_eq!(report.assets.len(), 1, "{report:#?}");
    assert!(
        asset(&report, "sprites:5").is_none(),
        "the parent timeline follows the renumbered child: {report:#?}"
    );
    let AssetChange::Renamed {
        old_key,
        new_key,
        old_id,
        new_id,
        ..
    } = &report.assets[0].change
    else {
        unreachable!("expected exactly one rename: {report:#?}");
    };
    assert_eq!(old_key.as_str(), "sprites:7");
    assert_eq!(new_key.as_str(), "assets.Child");
    assert_eq!((*old_id, *new_id), (Some(7), Some(70)));
    assert_eq!(
        (
            report.summary.renamed,
            report.summary.added,
            report.summary.removed
        ),
        (1, 0, 0),
        "{report:#?}"
    );

    let reverse = diff_swfs(&new, &old, &opts).unwrap();
    assert_eq!(reverse.summary, report.summary, "{reverse:#?}");
    assert_eq!(reverse.assets.len(), 1, "{reverse:#?}");
    let AssetChange::Renamed {
        old_key: rev_old,
        new_key: rev_new,
        old_id: rev_old_id,
        new_id: rev_new_id,
        ..
    } = &reverse.assets[0].change
    else {
        unreachable!("expected exactly one rename: {reverse:#?}");
    };
    assert_eq!(
        (rev_old.as_str(), rev_new.as_str()),
        ("assets.Child", "sprites:7")
    );
    assert_eq!((*rev_old_id, *rev_new_id), (Some(70), Some(7)));

    let mut buf: Vec<u8> = Vec::new();
    write_unified(&report, &mut buf, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(buf).unwrap();
    let line = text
        .lines()
        .find(|line| line.starts_with("> sprites "))
        .unwrap_or_else(|| panic!("the rename needs one arrow line: {text}"));
    assert!(line.ends_with(" id 7 -> 70)"), "{line}");
}

/// Two byte-identical binaries on the old side share one payload: id `1` carries symbol
/// `assets.OldName`, id `2` is anonymous. The new side has a single copy of the payload under
/// `assets.NewName`. The anonymous old asset is the one that gained a name, so it pairs with the
/// new named copy (a `Renamed`); the differently named old asset stays a separate
/// `Removed`. The old bucket head is the *named* leftover, and the old blind queue consumed it
/// against the new named one first (`rekeyable == false`), hiding the anonymous rename pairing
/// that sorted behind it.
#[test]
fn a_named_bucket_head_does_not_swallow_the_anonymous_rename() {
    let old = swf(
        10,
        vec![
            binary(1, b"shared"),
            binary(2, b"shared"),
            export_name(1, "assets.OldName"),
        ],
    );
    let new = swf(
        10,
        vec![binary(5, b"shared"), export_name(5, "assets.NewName")],
    );
    let opts = assets_only(&[DiffKind::Export(Kind::BinaryData)]);
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");

    // The anonymous old asset pairs with the new named copy: one rename, one removal.
    assert_eq!(
        (
            report.summary.renamed,
            report.summary.removed,
            report.summary.added,
            report.summary.modified
        ),
        (1, 1, 0, 0),
        "{report:#?}"
    );
    let renamed = report
        .assets
        .iter()
        .find(|asset| matches!(asset.change, AssetChange::Renamed { .. }))
        .unwrap_or_else(|| {
            panic!("the anonymous asset must rename into the new name: {report:#?}")
        });
    let AssetChange::Renamed {
        old_key,
        new_key,
        old_id,
        new_id,
        hash,
        ..
    } = &renamed.change
    else {
        unreachable!()
    };
    assert_eq!(old_key.as_str(), "binaryData:2");
    assert_eq!(new_key.as_str(), "assets.NewName");
    assert_eq!((*old_id, *new_id), (Some(2), Some(5)));
    assert_eq!(renamed.key, "assets.NewName");
    assert_eq!(
        hash.len(),
        64,
        "the full blake3 digest is kept on the entry: {hash}"
    );

    // The differently named old asset cannot pair with the new name: it stays removed.
    let removed = asset(&report, "assets.OldName")
        .unwrap_or_else(|| panic!("the differently named asset must stay removed: {report:#?}"));
    assert!(
        matches!(
            removed.change,
            AssetChange::Removed {
                old_id: Some(1),
                ..
            }
        ),
        "{report:#?}"
    );

    // Mirror: the reverse run pairs the same two payloads the other way and only flips which
    // side of the summary carries the leftover.
    let reverse = diff_swfs(&new, &old, &opts).unwrap();
    assert_eq!(
        (
            reverse.summary.renamed,
            reverse.summary.removed,
            reverse.summary.added,
            reverse.summary.modified
        ),
        (1, 0, 1, 0),
        "{reverse:#?}"
    );
    let reverse_renamed = reverse
        .assets
        .iter()
        .find(|asset| matches!(asset.change, AssetChange::Renamed { .. }))
        .unwrap_or_else(|| panic!("the rename must mirror: {reverse:#?}"));
    let AssetChange::Renamed {
        old_key: rev_old,
        new_key: rev_new,
        old_id: rev_old_id,
        new_id: rev_new_id,
        ..
    } = &reverse_renamed.change
    else {
        unreachable!()
    };
    assert_eq!(
        (rev_old.as_str(), rev_new.as_str()),
        ("assets.NewName", "binaryData:2")
    );
    assert_eq!((*rev_old_id, *rev_new_id), (Some(5), Some(2)));
    let reverse_added = asset(&reverse, "assets.OldName")
        .unwrap_or_else(|| panic!("the differently named asset must stay added: {reverse:#?}"));
    assert!(
        matches!(
            reverse_added.change,
            AssetChange::Added {
                new_id: Some(1),
                ..
            }
        ),
        "{reverse:#?}"
    );
}

/// The rename gets its own semantic-summary group (`renamed sprites (1)`) and renders as a
/// single `>` line with both keys, the shared digest, and no escape sequence when color is off.
#[test]
fn renamed_assets_get_their_own_summary_group_and_one_arrow_line() {
    let old = rekey_fixture(7, false);
    let new = rekey_fixture(7, true);
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();

    let group = report
        .semantic_summary(0)
        .groups
        .into_iter()
        .find(|group| group.label == "renamed sprites")
        .unwrap_or_else(|| panic!("the rename needs its own group: {report:#?}"));
    assert_eq!(group.total, 1);
    assert_eq!(group.entries, ["sprites:7 -> assets.Child"]);

    let AssetChange::Renamed { hash, bytes, .. } = &report.assets[0].change else {
        unreachable!("expected exactly one rename: {report:#?}");
    };
    let expected = format!(
        "> sprites sprites:7 -> assets.Child ({bytes} bytes, blake3 {}, id 7)",
        &hash[..12]
    );

    let mut buf: Vec<u8> = Vec::new();
    write_unified(&report, &mut buf, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(buf.clone()).unwrap();
    assert!(
        !text.contains('\u{1b}'),
        "plain output must stay escape free: {text}"
    );
    let assets = text
        .split_once("\n[assets]\n")
        .map(|(_, rest)| rest.split_once("\n[").map_or(rest, |(section, _)| section))
        .unwrap_or_else(|| panic!("missing [assets] section: {text}"));
    let rename_lines = assets
        .lines()
        .filter(|line| line.starts_with("> sprites "))
        .collect::<Vec<_>>();
    assert_eq!(rename_lines, [expected.as_str()], "{text}");
    assert_eq!(
        assets.lines().filter(|line| line.starts_with("> ")).count(),
        1,
        "a byte-identical rename is exactly one arrow line: {text}"
    );
    assert!(
        !assets
            .lines()
            .any(|line| line.starts_with("- sprites ") || line.starts_with("+ sprites ")),
        "the rename must not also render as a removal/addition: {text}"
    );

    // The output is plain text on every path: rendering again changes nothing.
    let mut again: Vec<u8> = Vec::new();
    write_unified(&report, &mut again, &RenderOptions::default()).unwrap();
    assert_eq!(again, buf);
}

// ---------------------------------------------------------------------------
// Sprite dependency-graph pairing: deep DAG chains in one pass, reference
// cycles with bounded oscillation-safe fixpoint rounds.
// ---------------------------------------------------------------------------

/// A deep chain of `depth` sprites: sprite i places sprite i-1, the outermost is placed on
/// the root timeline. All ids renumbered in lockstep must pair silently.
fn deep_sprite_chain(depth: u16, base: u16) -> Swf {
    let mut tags = Vec::new();
    for level in 0..depth {
        let id = base + level;
        let mut inner = Vec::new();
        if level > 0 {
            inner.push(place2(1, base + level - 1));
        }
        inner.push(Tag::new(code::SHOW_FRAME, vec![]));
        inner.push(Tag::new(code::END, vec![]));
        tags.push(sprite(id, inner));
    }
    tags.push(place2(1, base + depth - 1));
    tags.push(Tag::new(code::SHOW_FRAME, vec![]));
    tags.push(Tag::new(code::END, vec![]));
    swf(10, tags)
}

#[test]
fn deep_sprite_chain_renumbering_stays_silent_and_mirror_symmetric() {
    // 40 nested levels, every id shifted by the same delta: the reverse topological pass
    // pairs the leaf first, so each parent's digest is settled before its own pairing.
    let depth = 40;
    let old = deep_sprite_chain(depth, 100);
    let new = deep_sprite_chain(depth, 300);
    let opts = DiffOptions {
        kinds: [
            DiffKind::Export(Kind::Sprites),
            DiffKind::Export(Kind::Frames),
        ]
        .into(),
        ..Default::default()
    };
    let forward = diff_swfs(&old, &new, &opts).unwrap();
    let reverse = diff_swfs(&new, &old, &opts).unwrap();
    assert!(
        !forward.has_differences(),
        "a synchronized renumbering of a 40-deep chain is silent: {forward:#?}"
    );
    assert!(
        !reverse.has_differences(),
        "the mirror run is silent too: {reverse:#?}"
    );

    // The innermost leaf binary is referenced by the innermost sprite at id 100. Renumber
    // the leaf (3 -> 33) and move the reference with it, keeping the export name so the
    // leaf pairs across the move. The canonical outcome: the leaf is one IdShifted payload
    // (same bytes, new id), and every sprite resolves its reference to the same canonical
    // leaf, so no sprite is Modified or even IdShifted: the enclosing chain stays silent.
    // The plain/edited leaf ids below prove the leaf really moved instead of comparing two
    // movies with the same leaf id.
    let chain = |leaf_id: u16, leaf_data: &[u8]| {
        let mut tags = vec![binary(leaf_id, leaf_data)];
        for level in 0..depth {
            let id = 100 + level;
            let mut inner = Vec::new();
            if level > 0 {
                inner.push(place2(1, 100 + level - 1));
            }
            if level == 0 {
                inner.push(place2(2, leaf_id));
            }
            inner.push(Tag::new(code::SHOW_FRAME, vec![]));
            inner.push(Tag::new(code::END, vec![]));
            tags.push(sprite(id, inner));
        }
        // ExportAssets must precede the root End that `swf()` appends; anything after an
        // End tag sits in the timeline trailer and is never parsed.
        tags.push(export_name(leaf_id, "leaf"));
        tags.push(place2(1, 100 + depth - 1));
        swf(10, tags)
    };
    let plain = chain(3, b"leaf");
    let shifted = chain(33, b"leaf");
    let leaf_id = |movie: &Swf| {
        movie
            .timeline
            .tags
            .iter()
            .find(|t| t.code == code::DEFINE_BINARY_DATA)
            .and_then(Tag::character_id)
    };
    assert_eq!((leaf_id(&plain), leaf_id(&shifted)), (Some(3), Some(33)));
    // The innermost sprite timeline really references the moved leaf id on each side.
    let innermost_leaf_ref = |movie: &Swf| {
        let sprite = movie
            .timeline
            .tags
            .iter()
            .find(|t| t.character_id() == Some(100))
            .and_then(|t| t.sprite.as_ref())
            .unwrap();
        let place = sprite
            .tags
            .iter()
            .find(|t| t.code == code::PLACE_OBJECT2 && t.body.len() == 5)
            .unwrap();
        u16::from_le_bytes([place.body[3], place.body[4]])
    };
    assert_eq!((innermost_leaf_ref(&plain), innermost_leaf_ref(&shifted)), (3, 33));

    let chain_opts = assets_only(&[
        DiffKind::Export(Kind::Sprites),
        DiffKind::Export(Kind::BinaryData),
        DiffKind::Export(Kind::Frames),
    ]);
    for (a, b, expected_ids) in [
        (&plain, &shifted, (3u16, 33u16)),
        (&shifted, &plain, (33u16, 3u16)),
    ] {
        // Semantic mode: the pure id shift is suppressed, and every sprite reference
        // resolves through the paired leaf canonical, so no sprite or frame is reported.
        let semantic = diff_swfs(a, b, &DiffOptions {
            kinds: [
                DiffKind::Export(Kind::Sprites),
                DiffKind::Export(Kind::BinaryData),
                DiffKind::Export(Kind::Frames),
            ]
            .into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(semantic.assets.len(), 0, "{semantic:#?}");
        assert_eq!(semantic.summary.non_semantic_suppressed, 1, "{semantic:#?}");
        assert_eq!(semantic.summary.modified, 0, "{semantic:#?}");

        // Expanded mode: exactly the leaf binary is IdShifted; no sprite timeline changed.
        let expanded = diff_swfs(a, b, &chain_opts).unwrap();
        assert_eq!(expanded.assets.len(), 1, "{expanded:#?}");
        assert_eq!(expanded.assets[0].kind, Kind::BinaryData, "{expanded:#?}");
        assert_eq!(expanded.assets[0].key, "leaf", "{expanded:#?}");
        assert!(
            matches!(
                &expanded.assets[0].change,
                AssetChange::IdShifted { old_id, new_id, .. }
                    if (*old_id, *new_id) == expected_ids
            ),
            "{expanded:#?}"
        );
        assert_eq!(expanded.summary.modified, 1, "the IdShifted pair: {expanded:#?}");
    }

    // A real content edit of the leaf at the shifted id: the leaf pairs by name and is one
    // Modified binary, while the 40 sprites still resolve its canonical identity and stay
    // silent (their timelines did not change).
    let edited = chain(33, b"edited leaf");
    let report = diff_swfs(&plain, &edited, &DiffOptions {
        kinds: [
            DiffKind::Export(Kind::Sprites),
            DiffKind::Export(Kind::BinaryData),
            DiffKind::Export(Kind::Frames),
        ]
        .into(),
        ..Default::default()
    })
    .unwrap();
    let changed: Vec<_> = report
        .assets
        .iter()
        .map(|a| (a.kind, a.key.as_str()))
        .collect();
    assert_eq!(changed, [(Kind::BinaryData, "leaf")], "{report:#?}");
    assert!(
        matches!(
            &asset(&report, "leaf").unwrap().change,
            AssetChange::Modified {
                old_id: Some(3),
                new_id: Some(33),
                old_hash,
                new_hash,
                ..
            } if old_hash != new_hash
        ),
        "{report:#?}"
    );
    assert!(
        report.assets.iter().all(|a| a.kind != Kind::Sprites),
        "an edited leaf payload must not modify any enclosing sprite: {report:#?}"
    );
}

/// Two NAMED sprites that place each other (a reference cycle): their digests depend on
/// their own pairing, so the cyclic component's bounded fixpoint must settle. A lockstep
/// renumbering stays silent, and the mirror run reports the identical (empty) set.
#[test]
fn cyclic_sprite_pair_renumbers_silently_within_the_bounded_budget() {
    let cycle = |a: u16, b: u16| {
        // sprite a places b, sprite b places a; both carry export names so they pair as
        // named buckets.
        swf(
            10,
            vec![
                placed_sprite(a, 1, b),
                placed_sprite(b, 1, a),
                place2(1, a),
                export_name(a, "cycle.A"),
                export_name(b, "cycle.B"),
                Tag::new(code::SHOW_FRAME, vec![]),
                Tag::new(code::END, vec![]),
            ],
        )
    };
    let old = cycle(10, 11);
    let new = cycle(20, 21);
    let opts = DiffOptions {
        kinds: [
            DiffKind::Export(Kind::Sprites),
            DiffKind::Export(Kind::Frames),
        ]
        .into(),
        ..Default::default()
    };
    let forward = diff_swfs(&old, &new, &opts).unwrap();
    let reverse = diff_swfs(&new, &old, &opts).unwrap();
    assert!(
        !forward.has_differences(),
        "a synchronized renumbering of a named sprite cycle is silent: {forward:#?}"
    );
    assert!(
        !reverse.has_differences(),
        "the mirror run over a named sprite cycle is silent too: {reverse:#?}"
    );

    // Editing one member's timeline payload breaks the symmetry: exactly one Modified on the
    // sprite, none on its cycle partner.
    let edited = swf(
        10,
        vec![
            placed_sprite(20, 1, 21),
            sprite(
                21,
                vec![
                    place2(1, 20),
                    place2(2, 21),
                    Tag::new(code::SHOW_FRAME, vec![]),
                    Tag::new(code::END, vec![]),
                ],
            ),
            place2(1, 20),
            export_name(20, "cycle.A"),
            export_name(21, "cycle.B"),
            Tag::new(code::SHOW_FRAME, vec![]),
            Tag::new(code::END, vec![]),
        ],
    );
    let report = diff_swfs(&cycle(10, 11), &edited, &opts).unwrap();
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    let reverse = diff_swfs(&edited, &cycle(10, 11), &opts).unwrap();
    assert_eq!(reverse.summary.modified, 1, "mirror: {reverse:#?}");
}

/// UNNAMED sprites in a reference cycle (no export names to pair by): a pure lockstep
/// renumbering must pair them into IdShifted non-semantic entries (never Added/Removed),
/// and must terminate inside the bounded budget, mirror symmetrically. A genuinely
/// different/additional anonymous cycle still reports Added/Removed, proving anonymous
/// cycles are not paired unconditionally.
#[test]
fn cyclic_unnamed_sprites_stay_bounded_and_mirror_symmetric() {
    let cycle = |a: u16, b: u16| {
        swf(
            10,
            vec![
                placed_sprite(a, 1, b),
                placed_sprite(b, 1, a),
                place2(1, a),
                Tag::new(code::SHOW_FRAME, vec![]),
                Tag::new(code::END, vec![]),
            ],
        )
    };
    let old = cycle(10, 11);
    let new = cycle(20, 21);
    let semantic_opts = DiffOptions {
        kinds: [DiffKind::Export(Kind::Sprites)].into(),
        ..Default::default()
    };
    let expanded_opts = assets_only(&[DiffKind::Export(Kind::Sprites)]);

    // Semantic mode: the pure renumbering is suppressed, not reported as Added/Removed.
    let forward = diff_swfs(&old, &new, &semantic_opts).unwrap();
    let reverse = diff_swfs(&new, &old, &semantic_opts).unwrap();
    for (report, label) in [(&forward, "forward"), (&reverse, "reverse")] {
        assert_eq!(report.assets.len(), 0, "{label}: {report:#?}");
        assert_eq!(
            (report.summary.added, report.summary.removed, report.summary.modified),
            (0, 0, 0),
            "{label}: a lockstep renumbering of an anonymous cycle is non-semantic: {report:#?}"
        );
        assert_eq!(report.summary.non_semantic_suppressed, 2, "{label}: {report:#?}");
    }

    // Expanded mode: exactly the two cycle members surface as IdShifted with their old/new
    // ids swapped under the mirror.
    let forward = diff_swfs(&old, &new, &expanded_opts).unwrap();
    let reverse = diff_swfs(&new, &old, &expanded_opts).unwrap();
    for (report, label, expected) in [
        (&forward, "forward", vec![(10, 20), (11, 21)]),
        (&reverse, "reverse", vec![(20, 10), (21, 11)]),
    ] {
        assert_eq!(report.assets.len(), 2, "{label}: {report:#?}");
        let mut shifted: Vec<(u16, u16)> = report
            .assets
            .iter()
            .map(|asset| {
                assert_eq!(asset.kind, Kind::Sprites, "{label}: {report:#?}");
                match asset.change {
                    AssetChange::IdShifted { old_id, new_id, .. } => (old_id, new_id),
                    ref other => panic!("{label}: expected IdShifted, got {other:?}: {report:#?}"),
                }
            })
            .collect();
        shifted.sort_unstable();
        let mut expected = expected;
        expected.sort_unstable();
        assert_eq!(shifted, expected, "{label}: {report:#?}");
        assert_eq!(
            (report.summary.added, report.summary.removed),
            (0, 0),
            "{label}: {report:#?}"
        );
    }

    // Control: a genuinely new anonymous cycle (structurally different: two placements per
    // member) must still be Added, and under the mirror Removed; it must not be auto-paired
    // against the one-placement old cycle.
    let old_plain = swf(10, cycle_tags(10, 11));
    let mut new_tags = cycle_tags(20, 21);
    new_tags.extend(distinct_cycle_tags(30, 31));
    let new_added = swf(10, new_tags);
    let forward = diff_swfs(&old_plain, &new_added, &semantic_opts).unwrap();
    let reverse = diff_swfs(&new_added, &old_plain, &semantic_opts).unwrap();
    for (report, label, expected_added, expected_removed) in [
        (&forward, "forward", 2, 0),
        (&reverse, "reverse", 0, 2),
    ] {
        assert_eq!(
            report.summary.non_semantic_suppressed, 2,
            "{label}: the structurally identical cycle still shifts: {report:#?}"
        );
        assert_eq!(
            (report.summary.added, report.summary.removed),
            (expected_added, expected_removed),
            "{label}: structurally distinct anonymous cycle must be Added/Removed: {report:#?}"
        );
        assert_eq!(report.summary.modified, 0, "{label}: {report:#?}");
    }
    for (report, label) in [(&forward, "forward"), (&reverse, "reverse")] {
        let expanded = diff_swfs(
            if label == "forward" { &old_plain } else { &new_added },
            if label == "forward" { &new_added } else { &old_plain },
            &expanded_opts,
        )
        .unwrap();
        assert_eq!(expanded.assets.len(), 4, "{label}: {expanded:#?}");
        let mut added: Vec<u16> = expanded
            .assets
            .iter()
            .filter_map(|asset| match &asset.change {
                AssetChange::Added { new_id, .. } => *new_id,
                _ => None,
            })
            .collect();
        added.sort_unstable();
        let mut removed: Vec<u16> = report
            .assets
            .iter()
            .filter_map(|asset| match &asset.change {
                AssetChange::Removed { old_id, .. } => *old_id,
                _ => None,
            })
            .collect();
        removed.sort_unstable();
        if label == "forward" {
            assert_eq!(added, [30, 31], "{expanded:#?}");
            assert!(removed.is_empty(), "{report:#?}");
        } else {
            assert_eq!(removed, [30, 31], "{expanded:#?}");
            assert!(added.is_empty(), "{report:#?}");
        }
    }
}

fn cycle_tags(a: u16, b: u16) -> Vec<Tag> {
    // No root End/ShowFrame: swf() appends those after every supplied tag, and an early End
    // would push later tags into the trailer.
    vec![
        placed_sprite(a, 1, b),
        placed_sprite(b, 1, a),
        place2(1, a),
    ]
}

/// A distinct anonymous cycle: two placements per member instead of one.
fn distinct_cycle_tags(a: u16, b: u16) -> Vec<Tag> {
    vec![
        sprite(
            a,
            vec![
                place2(1, b),
                place2(2, b),
                Tag::new(code::SHOW_FRAME, vec![]),
                Tag::new(code::END, vec![]),
            ],
        ),
        sprite(
            b,
            vec![
                place2(1, a),
                place2(2, a),
                Tag::new(code::SHOW_FRAME, vec![]),
                Tag::new(code::END, vec![]),
            ],
        ),
        place2(1, a),
    ]
}

#[test]
fn literal_ordinal_suffix_in_export_name_never_collides_with_duplicate_ordinals() {
    let build = |entries: &[(u16, &str, &[u8])]| {
        let mut tags = Vec::new();
        for &(id, _, data) in entries {
            tags.push(binary(id, data));
        }
        for &(id, name, _) in entries {
            tags.push(export_name(id, name));
        }
        swf(10, tags)
    };
    let binary_payload = |movie: &Swf, id: u16| -> Vec<u8> {
        let tag = movie
            .timeline
            .tags
            .iter()
            .find(|t| t.code == code::DEFINE_BINARY_DATA && t.character_id() == Some(id))
            .unwrap_or_else(|| panic!("missing DefineBinaryData id {id}"));
        tag.body[6..].to_vec()
    };
    // Match each report entry back to the actual tag identities and payloads on both sides.
    // Returns a key->(old_id,new_id,old_payload,new_payload) map and rejects duplicate keys.
    let by_identity = |report: &lumen::diff::DiffReport, old: &Swf, new: &Swf| {
        let mut seen_keys = std::collections::BTreeMap::new();
        let mut seen_pairs = std::collections::BTreeSet::new();
        for a in &report.assets {
            let AssetChange::Modified { old_id, new_id, .. } = &a.change else {
                panic!("expected Modified for {}: {:?}", a.key, a.change);
            };
            let (Some(old_id), Some(new_id)) = (old_id, new_id) else {
                panic!("both sides must carry a tag id for {}: {report:#?}", a.key);
            };
            assert!(
                seen_keys.insert(a.key.clone(), (*old_id, *new_id)).is_none(),
                "duplicate output key {:?} in {report:#?}",
                a.key
            );
            assert!(
                seen_pairs.insert((*old_id, *new_id)),
                "two entries claim the same tag identity ({old_id}->{new_id}): {report:#?}"
            );
            assert_ne!(
                binary_payload(old, *old_id),
                binary_payload(new, *new_id),
                "entry {} must pair different tag payloads",
                a.key
            );
        }
        seen_keys
    };

    // ["Pic", "Pic", "Pic #2"] -> ["Pic", "Pic #2", "Pic #2 #2"]
    let old_fwd = build(&[(2, "Pic", b"old-a"), (4, "Pic", b"old-b"), (6, "Pic #2", b"old-c")]);
    let new_fwd = build(&[(2, "Pic", b"new-a"), (4, "Pic", b"new-b"), (6, "Pic #2", b"new-c")]);
    let fwd = diff_swfs(&old_fwd, &new_fwd, &DiffOptions::default()).unwrap();
    let fwd_keys = by_identity(&fwd, &old_fwd, &new_fwd);
    assert_eq!(fwd.assets.len(), 3, "{fwd:#?}");
    assert_eq!(
        fwd_keys,
        std::collections::BTreeMap::from([
            ("Pic".to_string(), (2, 2)),
            ("Pic #2".to_string(), (4, 4)),
            ("Pic #2 #2".to_string(), (6, 6)),
        ]),
        "the literal Pic #2 tag keeps its own ordinal while the second Pic gets #2: {fwd:#?}"
    );
    for (old_id, new_id, old_data, new_data) in [
        (2, 2, b"old-a".as_slice(), b"new-a".as_slice()),
        (4, 4, b"old-b".as_slice(), b"new-b".as_slice()),
        (6, 6, b"old-c".as_slice(), b"new-c".as_slice()),
    ] {
        assert_eq!(binary_payload(&old_fwd, old_id), old_data);
        assert_eq!(binary_payload(&new_fwd, new_id), new_data);
    }

    // ["Pic #2", "Pic", "Pic"] -> ["Pic #2", "Pic", "Pic #3"]
    let old_rev = build(&[(2, "Pic #2", b"old-c"), (4, "Pic", b"old-a"), (6, "Pic", b"old-b")]);
    let new_rev = build(&[(2, "Pic #2", b"new-c"), (4, "Pic", b"new-a"), (6, "Pic", b"new-b")]);
    let rev = diff_swfs(&old_rev, &new_rev, &DiffOptions::default()).unwrap();
    let rev_keys = by_identity(&rev, &old_rev, &new_rev);
    assert_eq!(rev.assets.len(), 3, "{rev:#?}");
    assert_eq!(
        rev_keys,
        std::collections::BTreeMap::from([
            ("Pic".to_string(), (4, 4)),
            ("Pic #2".to_string(), (2, 2)),
            ("Pic #3".to_string(), (6, 6)),
        ]),
        "the literal Pic #2 tag must not steal Pic from id 4: {rev:#?}"
    );
}

// ---------------------------------------------------------------------------
// Imported symbol identity (ImportAssets/ImportAssets2): `(URL, name)` is the
// identity that feeds the id map, not the local character id.
// ---------------------------------------------------------------------------

/// An ImportAssets tag importing `count` symbols from `url`: the entries follow as
/// `(id, name)` pairs given by `imports`.
fn import_assets2(url: &str, imports: &[(u16, &str)]) -> Tag {
    let mut body = url.as_bytes().to_vec();
    body.push(0);
    body.extend([0, 0]); // ImportAssets2's two reserved bytes
    body.extend((imports.len() as u16).to_le_bytes());
    for (id, name) in imports {
        body.extend(id.to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        body.push(0);
    }
    Tag::new(code::IMPORT_ASSETS2, body)
}

/// Both frames compare only against placements, so the fix cannot lean on any
/// other asset kind being visible.
fn frames_only() -> DiffOptions {
    assets_only(&[DiffKind::Export(Kind::Frames)])
}

/// Asserts that a report contains exactly the root frame timeline as a semantic Modified
/// asset, with real differing full-length digests, and returns those digests.
fn assert_frames_modified<'a>(report: &'a lumen::diff::DiffReport, context: &str) -> (&'a str, &'a str) {
    assert_eq!(report.assets.len(), 1, "{context}: {report:#?}");
    assert_eq!(report.assets[0].kind, Kind::Frames, "{context}: {report:#?}");
    assert_eq!(report.assets[0].key, "frames:root", "{context}: {report:#?}");
    let AssetChange::Modified {
        old_hash, new_hash, ..
    } = &report.assets[0].change
    else {
        panic!("{context}: expected Modified frames:root: {report:#?}");
    };
    assert_eq!(old_hash.len(), 64, "{context}: {report:#?}");
    assert_eq!(new_hash.len(), 64, "{context}: {report:#?}");
    assert_ne!(old_hash, new_hash, "{context}: {report:#?}");
    assert_eq!(report.summary.modified, 1, "{context}: {report:#?}");
    (old_hash, new_hash)
}

#[test]
fn imported_symbol_id_swap_with_following_placements_is_silent() {
    // Hero/Enemy keep their (url, name) identity; only the local ids swap, and
    // the root placements follow. A frames-only diff must stay silent in both
    // directions — the import identity, not the raw id, resolves the reference.
    let movie = |hero: u16, enemy: u16| {
        swf(
            10,
            vec![
                import_assets2("library.swf", &[(hero, "Hero"), (enemy, "Enemy")]),
                place2(1, hero),
                place2(2, enemy),
            ],
        )
    };
    let old = movie(1, 2);
    let new = movie(2, 1);
    for (a, b) in [(&old, &new), (&new, &old)] {
        let report = diff_swfs(a, b, &frames_only()).unwrap();
        assert!(
            !report.assets.iter().any(|asset| asset.kind == Kind::Frames),
            "a synchronized import renumbering is not a timeline change: {report:#?}"
        );
        assert!(
            !report.has_differences(),
            "the import swap must stay silent end to end: {report:#?}"
        );
        assert!(report.assets.is_empty(), "{report:#?}");
        assert!(report.warnings.is_empty(), "{report:#?}");
    }
}

/// A changed source URL is a real difference even when every `(id, name)` entry
/// survives unchanged: the placement references a symbol of a different library.
#[test]
fn changed_import_url_reports_a_frame_difference() {
    let movie = |url: &str| {
        swf(
            10,
            vec![
                import_assets2(url, &[(1, "Hero"), (2, "Enemy")]),
                place2(1, 1),
                place2(2, 2),
            ],
        )
    };
    let old = movie("library.swf");
    let new = movie("library2.swf");
    let forward = diff_swfs(&old, &new, &frames_only()).unwrap();
    let (old_hash, new_hash) = assert_frames_modified(&forward, "changed import URL");
    let reverse = diff_swfs(&new, &old, &frames_only()).unwrap();
    let (reverse_old_hash, reverse_new_hash) = assert_frames_modified(&reverse, "changed import URL reverse");
    assert_eq!(
        (reverse_old_hash, reverse_new_hash),
        (new_hash, old_hash),
        "reverse must mirror the frame digests: {reverse:#?}"
    );
}

/// The same import tag with the same local ids but two entries whose names
/// traded places is a real difference: the placements now show the other
/// library symbol, and nothing in the identity mapping pairs `Hero` on one side
/// with `Enemy` on the other.
#[test]
fn swapped_import_names_at_unchanged_ids_report_a_difference() {
    let movie = |first: &str, second: &str| {
        swf(
            10,
            vec![
                import_assets2("library.swf", &[(1, first), (2, second)]),
                place2(1, 1),
                place2(2, 2),
            ],
        )
    };
    let old = movie("Hero", "Enemy");
    let new = movie("Enemy", "Hero");
    let forward = diff_swfs(&old, &new, &frames_only()).unwrap();
    let (old_hash, new_hash) = assert_frames_modified(&forward, "swapped import names");
    let reverse = diff_swfs(&new, &old, &frames_only()).unwrap();
    let (reverse_old_hash, reverse_new_hash) = assert_frames_modified(&reverse, "swapped import names reverse");
    assert_eq!(
        (reverse_old_hash, reverse_new_hash),
        (new_hash, old_hash),
        "reverse must mirror the frame digests: {reverse:#?}"
    );
}

#[test]
fn imported_symbols_pair_across_both_import_tag_codes() {
    // ImportAssets (57) has no reserved word between URL and count; the id map
    // must treat both tag codes the same way.
    let movie = |code: u16, hero: u16, enemy: u16| {
        let mut body = b"library.swf".to_vec();
        body.push(0);
        if code == code::IMPORT_ASSETS2 {
            body.extend([0, 0]);
        }
        body.extend(2u16.to_le_bytes());
        for (id, name) in [(hero, "Hero"), (enemy, "Enemy")] {
            body.extend(id.to_le_bytes());
            body.extend_from_slice(name.as_bytes());
            body.push(0);
        }
        swf(
            10,
            vec![Tag::new(code, body), place2(1, hero), place2(2, enemy)],
        )
    };
    let old = movie(code::IMPORT_ASSETS, 1, 2);
    let new = movie(code::IMPORT_ASSETS2, 2, 1);
    for (a, b) in [(&old, &new), (&new, &old)] {
        let report = diff_swfs(a, b, &frames_only()).unwrap();
        assert!(
            !report.has_differences(),
            "tag code 57 vs 71 must not change the identity of the same import list: {report:#?}"
        );
        assert!(report.assets.is_empty(), "{report:#?}");
        assert!(report.warnings.is_empty(), "{report:#?}");
    }
}

// ---------------------------------------------------------------------------
// Buttons referencing renumbered anonymous sprites: the stage-3 button digest
// depends on the stage-4 sprite pairing, so the final id map must re-decide the
// button outcomes.
// ---------------------------------------------------------------------------

/// DefineButton2(`id`) whose only state record places `char_id` at `depth`.
fn button2_placing(id: u16, char_id: u16, depth: u16) -> Tag {
    let mut w = lumen::io::Writer::new();
    w.u16(id);
    w.u8(0); // flags
    w.u16(0); // action_offset
    w.u8(0x01); // StateUp
    w.u16(char_id);
    w.u16(depth);
    w.u8(0x00); // identity MATRIX
    w.u8(0x00); // identity CXFORMMWITHALPHA (identity)
    w.u8(0x00); // CharacterEndFlag
    Tag::new(code::DEFINE_BUTTON2, w.data)
}

#[test]
fn button_and_anonymous_sprite_renumbering_together_stays_a_shift() {
    // Old: DefineButton2(20) places anonymous Sprite(10) (one ShowFrame timeline).
    // New: both ids moved by +100 in lockstep. A button digest is display records
    // with the child id canonicalized, so after the sprite pairs, the two button
    // hashes are equal: one IdShifted pair, never one removal plus one addition.
    let movie = |button: u16, sprite_id: u16| {
        swf(
            10,
            vec![
                sprite(sprite_id, vec![Tag::new(code::SHOW_FRAME, vec![])]),
                button2_placing(button, sprite_id, 1),
            ],
        )
    };
    let old = movie(20, 10);
    let new = movie(120, 110);
    let opts = assets_only(&[DiffKind::Export(Kind::Buttons), DiffKind::Export(Kind::Sprites)]);
    let forward = diff_swfs(&old, &new, &opts).unwrap();
    let reverse = diff_swfs(&new, &old, &opts).unwrap();
    for (report, label, expected) in [
        (&forward, "forward", vec![(Kind::Buttons, 20, 120), (Kind::Sprites, 10, 110)]),
        (&reverse, "reverse", vec![(Kind::Buttons, 120, 20), (Kind::Sprites, 110, 10)]),
    ] {
        assert_eq!(
            (report.summary.added, report.summary.removed),
            (0, 0),
            "{label}: a lockstep renumbering must not read as add/remove: {report:#?}"
        );
        assert_eq!(
            report.assets.len(),
            expected.len(),
            "{label}: exactly the button and sprite shift entries: {report:#?}"
        );
        let mut actual: Vec<(Kind, u16, u16)> = report
            .assets
            .iter()
            .map(|asset| match asset.change {
                AssetChange::IdShifted { old_id, new_id, .. } => (asset.kind, old_id, new_id),
                ref other => panic!("{label}: expected IdShifted for {}, got {other:?}: {report:#?}", asset.key),
            })
            .collect();
        actual.sort_unstable();
        let mut expected = expected;
        expected.sort_unstable();
        assert_eq!(actual, expected, "{label}: {report:#?}");
        assert_eq!(report.summary.modified, 2, "{label}: {report:#?}");
        assert_eq!(
            report.assets.iter().filter(|a| a.kind == Kind::Buttons).count(),
            1,
            "{label}: the button must be present, not vacuously all-IdShifted: {report:#?}"
        );
    }

    // Without non-semantic detail the whole renumbering is suppressed.
    let plain = DiffOptions {
        kinds: [DiffKind::Export(Kind::Buttons), DiffKind::Export(Kind::Sprites)].into(),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &plain).unwrap();
    assert!(!report.has_differences(), "{report:#?}");
}

/// The button id stays while its anonymous sprite is renumbered and the button
/// record follows to the new id: the child pairs, so the canonicalized button
/// digest is unchanged and the report stays silent.
#[test]
fn button_following_its_anonymous_sprite_renumbering_stays_silent() {
    let movie = |sprite_id: u16, button_child: u16| {
        swf(
            10,
            vec![
                sprite(sprite_id, vec![Tag::new(code::SHOW_FRAME, vec![])]),
                button2_placing(20, button_child, 1),
            ],
        )
    };
    let old = movie(10, 10);
    let new = movie(110, 110);
    let opts = DiffOptions {
        kinds: [DiffKind::Export(Kind::Buttons)].into(),
        ..Default::default()
    };
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert!(
        !report.has_differences(),
        "the button followed its paired child, so nothing changed: {report:#?}"
    );
}

/// A genuinely different sprite behind the same button state: the child does not
/// pair, so the button now places another character and that is a real edit.
#[test]
fn button_pointing_at_a_different_sprite_reports_a_change() {
    let old = swf(
        10,
        vec![
            sprite(10, vec![Tag::new(code::SHOW_FRAME, vec![])]),
            button2_placing(20, 10, 1),
        ],
    );
    let new = swf(
        10,
        vec![
            sprite(
                110,
                vec![
                    Tag::new(code::SHOW_FRAME, vec![]),
                    Tag::new(code::SHOW_FRAME, vec![]),
                ],
            ),
            button2_placing(20, 110, 1),
        ],
    );
    let opts = assets_only(&[DiffKind::Export(Kind::Buttons)]);
    let report = diff_swfs(&old, &new, &opts).unwrap();
    assert_eq!(report.assets.len(), 1, "{report:#?}");
    assert_eq!(report.assets[0].key, "buttons:20");
    assert!(
        matches!(&report.assets[0].change, AssetChange::Modified { .. }),
        "the button's placed child genuinely moved identity: {report:#?}"
    );
}

/// A lockstep button+sprite renumbering whose placement depth also changed: the child still
/// pairs, but the state record itself differs, so the two button payloads no longer hash equal
/// and the button cannot be folded into an id shift. An unnamed button has no symbol name to
/// pair by, so the outcome is one removal plus one addition instead of a silent shift.
#[test]
fn button_placement_depth_change_reports_a_change() {
    let movie = |button: u16, sprite_id: u16, depth: u16| {
        swf(
            10,
            vec![
                sprite(sprite_id, vec![Tag::new(code::SHOW_FRAME, vec![])]),
                button2_placing(button, sprite_id, depth),
            ],
        )
    };
    let old = movie(20, 10, 1);
    let new = movie(120, 110, 2);
    for opts in [
        assets_only(&[DiffKind::Export(Kind::Buttons)]),
        DiffOptions {
            kinds: [DiffKind::Export(Kind::Buttons)].into(),
            ..Default::default()
        },
    ] {
        let report = diff_swfs(&old, &new, &opts).unwrap();
        assert!(
            report.has_differences(),
            "an edited button state record is not an id shift: {report:#?}"
        );
        assert_eq!(
            (report.summary.added, report.summary.removed, report.summary.modified),
            (1, 1, 0),
            "the renumbered, re-hashed button cannot pair or shift: {report:#?}"
        );
        assert!(
            report.assets.iter().any(|asset| asset.kind == Kind::Buttons
                && asset.key == "buttons:20"
                && matches!(asset.change, AssetChange::Removed { .. })),
            "{report:#?}"
        );
        assert!(
            report.assets.iter().any(|asset| asset.kind == Kind::Buttons
                && asset.key == "buttons:120"
                && matches!(asset.change, AssetChange::Added { .. })),
            "{report:#?}"
        );
        assert!(
            !report
                .assets
                .iter()
                .any(|asset| matches!(asset.change, AssetChange::IdShifted { .. })),
            "a changed payload is never suppressed as an id shift: {report:#?}"
        );
    }
}

/// A button placed on the root timeline alongside its renumbered anonymous
/// sprite: the root frame timeline must follow the id map and stay silent, in
/// both directions, with frames as the only compared kind.
#[test]
fn root_placed_button_and_sprite_lockstep_renumbering_keeps_frames_clean() {
    let movie = |button: u16, sprite_id: u16| {
        swf(
            10,
            vec![
                sprite(sprite_id, vec![Tag::new(code::SHOW_FRAME, vec![])]),
                button2_placing(button, sprite_id, 1),
                place2(1, button),
            ],
        )
    };
    let old = movie(20, 10);
    let new = movie(120, 110);
    for (a, b) in [(&old, &new), (&new, &old)] {
        let report = diff_swfs(a, b, &frames_only()).unwrap();
        assert!(
            !report.assets.iter().any(|asset| asset.kind == Kind::Frames),
            "the root placement follows the renumbered button: {report:#?}"
        );
        assert!(
            !report.has_differences(),
            "a lockstep button+sprite renumbering is silent end to end: {report:#?}"
        );
    }
}

#[test]
fn lossless_bitmap_fixture_has_valid_zlib_and_compares_pixels_without_warnings() {
    let old = swf(10, vec![lossless_bitmap(1)]);
    let new = swf(10, vec![lossless_bitmap_rgba(1, [0, 255, 0, 0])]);
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    assert!(report.warnings.is_empty(), "valid zlib fixture must emit no decode warnings: {report:#?}");
    assert_eq!(report.assets.len(), 1, "{report:#?}");
    let AssetChange::Modified {
        image: Some(image), ..
    } = &report.assets[0].change
    else {
        panic!("expected decoded image comparison: {report:#?}");
    };
    assert_eq!(image.old_dimensions, (1, 1));
    assert_eq!(image.new_dimensions, (1, 1));
    assert!(!image.pixel_equal);
    assert_eq!(image.changed_pixels, Some(1));
    assert_eq!(image.total_pixels, Some(1));
}

#[test]
fn r01_dangling_and_recovered_symbol_class_binding_reports_modified() {
    let old = swf(
        10,
        vec![
            binary(5, b"payload"),
            export_name(5, "LogoExport"),
            symbol_class(&[(5, "Logo")]),
        ],
    );
    let dangling = swf(
        10,
        vec![
            binary(6, b"payload"),
            export_name(6, "LogoExport"),
            symbol_class(&[(5, "Logo")]),
        ],
    );
    let synced = swf(
        10,
        vec![
            binary(6, b"payload"),
            export_name(6, "LogoExport"),
            symbol_class(&[(6, "Logo")]),
        ],
    );
    for (is_default, opts) in [
        (
            true,
            DiffOptions::default(),
        ),
        (
            false,
            DiffOptions {
                kinds: [DiffKind::Bindings].into(),
                ..Default::default()
            },
        ),
    ] {
        for (a, b, old_prefix, new_prefix) in [
            (&old, &dangling, "id:5 (asset #", "id:5 (unresolved)"),
            (&dangling, &old, "id:5 (unresolved)", "id:5 (asset #"),
        ] {
            let report = diff_swfs(a, b, &opts).unwrap();
            assert!(report.has_differences(), "{report:#?}");
            let logo = report
                .bindings
                .iter()
                .find(|b| b.kind == BindingKind::SymbolClass && b.name == "Logo")
                .unwrap_or_else(|| panic!("expected Logo binding Modified: {report:#?}"));
            let BindingChange::Modified {
                old_target,
                new_target,
            } = &logo.change
            else {
                panic!("expected Logo binding Modified: {report:#?}");
            };
            assert!(old_target.starts_with(old_prefix), "{report:#?}");
            assert!(new_target.starts_with(new_prefix), "{report:#?}");
            assert_eq!(report.bindings.len(), 1, "{report:#?}");
            assert!(report.warnings.is_empty(), "{report:#?}");
            assert_eq!(report.summary.modified, 1, "{report:#?}");
            // The paired binary's id shift and the ExportAssets renumbering are both pure
            // non-semantic shifts; the known binding holds no fabricated asset entry.
            assert!(report.assets.is_empty(), "{report:#?}");
            assert_eq!(
                report.summary.non_semantic_suppressed,
                if is_default { 2 } else { 1 },
                "{report:#?}"
            );
        }
        let sync = diff_swfs(&old, &synced, &opts).unwrap();
        assert!(!sync.has_differences(), "{sync:#?}");
        assert!(sync.bindings.is_empty(), "{sync:#?}");
        assert!(sync.assets.is_empty(), "{sync:#?}");
        assert!(sync.warnings.is_empty(), "{sync:#?}");
        // Both the ExportAssets and SymbolClass bindings follow the lockstep move; the binary
        // id shift is only counted when asset kinds are part of the run.
        assert_eq!(
            sync.summary.non_semantic_suppressed,
            if is_default { 3 } else { 2 },
            "the lockstep moves across the binary and both bindings stay non-semantic: {sync:#?}"
        );
    }
}

fn import_assets2_with_digest(url: &str, digest: [u8; 20], imports: &[(u16, &str)]) -> Tag {
    let mut body = url.as_bytes().to_vec();
    body.push(0);
    body.extend([1, 1]); // downloadNow = 1, hasDigest = 1
    body.extend(digest);
    body.extend((imports.len() as u16).to_le_bytes());
    for (id, name) in imports {
        body.extend(id.to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        body.push(0);
    }
    Tag::new(code::IMPORT_ASSETS2, body)
}

#[test]
fn import_assets2_with_sha1_digest_handles_renumber_symbol_swap_and_url_swap() {
    // Non-zero digest bytes would be misread as count if the 20-byte digest were not skipped.
    let digest = [0xfe; 20];
    let movie = |url: &str, entries: &[(u16, &str)], p1: u16, p2: u16| {
        swf(
            10,
            vec![
                import_assets2_with_digest(url, digest, entries),
                place2(1, p1),
                place2(2, p2),
            ],
        )
    };

    // 1. Synchronized renumbering stays silent.
    let old = movie("lib.swf", &[(1, "Hero"), (2, "Enemy")], 1, 2);
    let renumbered = movie("lib.swf", &[(11, "Hero"), (12, "Enemy")], 11, 12);
    for (a, b) in [(&old, &renumbered), (&renumbered, &old)] {
        let report = diff_swfs(a, b, &frames_only()).unwrap();
        assert!(!report.has_differences(), "renumbering with digest must stay silent: {report:#?}");
        assert!(
            !report.assets.iter().any(|a| a.kind == Kind::Frames),
            "renumbering with digest must not modify the frame timeline: {report:#?}"
        );
        assert!(report.warnings.is_empty(), "{report:#?}");
    }

    // 2. Symbol swap at fixed IDs reports a frame difference, mirrored by the reverse run.
    let swapped = movie("lib.swf", &[(1, "Enemy"), (2, "Hero")], 1, 2);
    let forward = diff_swfs(&old, &swapped, &frames_only()).unwrap();
    let (old_hash, new_hash) = assert_frames_modified(&forward, "symbol swap with digest");
    let reverse = diff_swfs(&swapped, &old, &frames_only()).unwrap();
    let (reverse_old_hash, reverse_new_hash) = assert_frames_modified(&reverse, "symbol swap with digest reverse");
    assert_eq!(
        (reverse_old_hash, reverse_new_hash),
        (new_hash, old_hash),
        "symbol swap digests must mirror: {reverse:#?}"
    );

    // 3. URL swap at fixed IDs reports a frame difference, mirrored by the reverse run.
    let new_url = movie("lib_v2.swf", &[(1, "Hero"), (2, "Enemy")], 1, 2);
    let forward = diff_swfs(&old, &new_url, &frames_only()).unwrap();
    let (old_hash, new_hash) = assert_frames_modified(&forward, "URL swap with digest");
    let reverse = diff_swfs(&new_url, &old, &frames_only()).unwrap();
    let (reverse_old_hash, reverse_new_hash) = assert_frames_modified(&reverse, "URL swap with digest reverse");
    assert_eq!(
        (reverse_old_hash, reverse_new_hash),
        (new_hash, old_hash),
        "URL swap digests must mirror: {reverse:#?}"
    );
}

fn edit_text_with_font_class(id: u16, font_class: &str, var_name: &str, text: &str) -> Tag {
    let mut w = lumen::io::Writer::new();
    w.u16(id);
    Rect { x_min: 0, x_max: 200, y_min: 0, y_max: 100 }.write(&mut w);
    w.u8(0x80); // f1: HasText = 1, HasFont = 0
    w.u8(0x80); // f2: HasFontClass = 1
    w.string(font_class);
    w.u16(240); // FontHeight (present because HasFontClass is set)
    w.string(var_name);
    w.string(text);
    Tag::new(code::DEFINE_EDIT_TEXT, w.data)
}

#[test]
fn edit_text_with_only_has_font_class_emits_real_text_hunk_and_variable() {
    let old = swf(10, vec![edit_text_with_font_class(7, "HudFont", "score", "old value")]);
    let new = swf(10, vec![edit_text_with_font_class(7, "HudFont", "score", "new value")]);
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    assert!(report.warnings.is_empty(), "{report:#?}");
    assert_eq!(report.assets.len(), 1, "{report:#?}");
    let AssetChange::Modified { details, text_hunks, .. } = &report.assets[0].change else {
        panic!("expected Modified text asset: {report:#?}");
    };
    assert!(details.is_empty(), "unchanged metadata fields must not drift: {details:#?}");
    let lines: Vec<&lumen::diff::DiffLine> =
        text_hunks.iter().flat_map(|h| h.lines.iter()).collect();
    assert!(
        lines.contains(&&lumen::diff::DiffLine::Delete("old value".into()))
            && lines.contains(&&lumen::diff::DiffLine::Insert("new value".into())),
        "{lines:?}"
    );
}

fn edit_text_with_font(id: u16, font_id: u16, text: &str) -> Tag {
    let mut w = lumen::io::Writer::new();
    w.u16(id);
    Rect { x_min: 0, x_max: 200, y_min: 0, y_max: 100 }.write(&mut w);
    w.u8(0x81); // f1: HasText = 1, HasFont = 1
    w.u8(0x00); // f2: 0
    w.u16(font_id);
    w.u16(240); // FontHeight
    w.string("labelVar");
    w.string(text);
    Tag::new(code::DEFINE_EDIT_TEXT, w.data)
}

#[test]
fn edit_text_change_with_synced_font_renumber_omits_spurious_font_id_detail() {
    let old = swf(10, vec![font2(10, "Arial"), edit_text_with_font(50, 10, "Hello")]);
    let new = swf(10, vec![font2(20, "Arial"), edit_text_with_font(50, 20, "World")]);
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    let text = report
        .assets
        .iter()
        .find(|a| a.kind == Kind::Texts)
        .unwrap_or_else(|| panic!("{report:#?}"));
    let AssetChange::Modified { details, text_hunks, .. } = &text.change else {
        panic!("{report:#?}");
    };
    assert!(
        !details.iter().any(|d| d.field == "Font ID"),
        "canonical-same Font ID renumber must not leak as a semantic detail: {details:#?}"
    );
    assert!(!text_hunks.is_empty(), "real text hunk must still be emitted: {report:#?}");

    // Expanded mode keeps the raw Font ID detail visible.
    let expanded = diff_swfs(
        &old,
        &new,
        &DiffOptions {
            show_non_semantic: true,
            ..Default::default()
        },
    )
    .unwrap();
    let text_exp = expanded
        .assets
        .iter()
        .find(|a| a.kind == Kind::Texts)
        .unwrap();
    let AssetChange::Modified { details, .. } = &text_exp.change else {
        panic!("{expanded:#?}");
    };
    assert!(
        details.iter().any(|d| d.field == "Font ID" && d.old == "10" && d.new == "20"),
        "{details:#?}"
    );

    // Changing to a genuinely different font keeps Font ID in semantic mode.
    let diff_font = swf(10, vec![font2(20, "Times"), edit_text_with_font(50, 20, "World")]);
    let diff_report = diff_swfs(&old, &diff_font, &DiffOptions::default()).unwrap();
    let text_diff = diff_report
        .assets
        .iter()
        .find(|a| a.kind == Kind::Texts)
        .unwrap();
    let AssetChange::Modified { details, .. } = &text_diff.change else {
        panic!("{diff_report:#?}");
    };
    assert!(
        details.iter().any(|d| d.field == "Font ID" && d.old == "10" && d.new == "20"),
        "real font change must keep Font ID detail: {details:#?}"
    );
}

#[test]
fn in_memory_frame_rate_edit_updates_frame_rate_8_8_for_direct_diff() {
    let old = swf(10, vec![]);
    let mut new = old.clone();
    new.frame_rate = 25.0;
    let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
    assert!(
        report
            .header
            .iter()
            .any(|f| f.field == "frame rate" && f.old == "24" && f.new == "25"),
        "{report:#?}"
    );
    let reverse = diff_swfs(&new, &old, &DiffOptions::default()).unwrap();
    assert!(
        reverse
            .header
            .iter()
            .any(|f| f.field == "frame rate" && f.old == "25" && f.new == "24"),
        "{reverse:#?}"
    );
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("frame rate: 24 -> 25"), "{text}");
}
