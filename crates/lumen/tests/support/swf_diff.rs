#![allow(dead_code)]

#[path = "abc_validate.rs"]
pub mod abc_validate;

use lumen::abc::{Abc, MethodBody, MethodInfo};
use lumen::tags::code;
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf, Tag};

/// Serializes an ABC fixture and rejects any byte-level defect before a DoABC tag is built.
pub fn abc_to_bytes(abc: &Abc) -> Vec<u8> {
    let bytes = abc.to_bytes();
    abc_validate::assert_valid_abc_fixture(&bytes, "ABC fixture");
    bytes
}

fn build_do_abc2_tag(flags: u32, name: &[u8], abc_bytes: &[u8]) -> Tag {
    let mut body = flags.to_le_bytes().to_vec();
    body.extend_from_slice(name);
    body.push(0);
    body.extend_from_slice(abc_bytes);
    Tag::new(code::DO_ABC2, body)
}

/// Builds a DoABC2 tag after validating its ABC payload. Every healthy fixture tag should go
/// through this entry so a malformed payload fails in the fixture builder, not later as a
/// degraded comparison.
pub fn do_abc2_tag(flags: u32, name: &[u8], abc_bytes: &[u8]) -> Tag {
    abc_validate::assert_valid_abc_fixture(abc_bytes, "DoABC2 ABC payload");
    build_do_abc2_tag(flags, name, abc_bytes)
}

/// Builds a healthy DoABC2 tag from an `Abc` value with a single validation pass.
pub fn do_abc2_tag_from_abc(flags: u32, name: &[u8], abc: &Abc) -> Tag {
    let bytes = abc.to_bytes();
    abc_validate::assert_valid_abc_fixture(&bytes, "DoABC2 ABC payload");
    build_do_abc2_tag(flags, name, &bytes)
}

/// Builds a DoABC2 tag whose ABC payload is intentionally corrupt; the declared defect kinds
/// make the exemption explicit instead of silently skipping validation.
pub fn do_abc2_tag_with_defects(
    flags: u32,
    name: &[u8],
    abc_bytes: &[u8],
    label: &str,
    expected: &[abc_validate::AbcFixtureDefectKind],
) -> Tag {
    abc_validate::assert_deliberately_invalid_abc_fixture(abc_bytes, label, expected);
    build_do_abc2_tag(flags, name, abc_bytes)
}

/// Builds a legacy DoABC tag after validating its ABC payload.
pub fn do_abc_tag(abc_bytes: &[u8]) -> Tag {
    abc_validate::assert_valid_abc_fixture(abc_bytes, "DoABC ABC payload");
    Tag::new(code::DO_ABC, abc_bytes.to_vec())
}

/// Builds a legacy DoABC tag whose ABC payload is intentionally corrupt.
pub fn do_abc_tag_with_defects(
    abc_bytes: &[u8],
    label: &str,
    expected: &[abc_validate::AbcFixtureDefectKind],
) -> Tag {
    abc_validate::assert_deliberately_invalid_abc_fixture(abc_bytes, label, expected);
    Tag::new(code::DO_ABC, abc_bytes.to_vec())
}

pub fn build_swf(version: u8, frame_rate: f32, min_frame_count: u16, mut tags: Vec<Tag>) -> Swf {
    // The test fixtures sometimes supply their own root END; replace it so any padding frames
    // stay on the root timeline and the stream still ends with a single END.
    tags.retain(|tag| tag.code != code::END);
    // Only top-level SHOW_FRAMEs divide root frames; sprite-internal frames live inside
    // DEFINE_SPRITE bodies and are never counted or added here.
    let mut root_frames = tags.iter().filter(|tag| tag.code == code::SHOW_FRAME).count() as u16;
    // A trailing non-SHOW_FRAME tag leaves the current frame open; close it exactly once so
    // the header matches the real root frame boundaries.
    if tags.last().is_some_and(|tag| tag.code != code::SHOW_FRAME) {
        tags.push(Tag::new(code::SHOW_FRAME, vec![]));
        root_frames += 1;
    }
    // Pad up to the requested minimum, keeping existing frame delimiters where they are.
    while root_frames < min_frame_count {
        tags.push(Tag::new(code::SHOW_FRAME, vec![]));
        root_frames += 1;
    }
    tags.push(Tag::new(code::END, vec![]));
    let bytes = Swf::new(
        version,
        Rect {
            x_min: 0,
            x_max: 800,
            y_min: 0,
            y_max: 600,
        },
        frame_rate,
        root_frames,
        tags,
    )
    .save(&SaveOptions {
        compression: Compression::None,
        encrypt: false,
    })
    .unwrap();
    Swf::parse(&bytes).unwrap()
}

pub fn binary(id: u16, data: &[u8]) -> Tag {
    let mut body = id.to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend_from_slice(data);
    Tag::new(code::DEFINE_BINARY_DATA, body)
}

pub fn export_name(id: u16, name: &str) -> Tag {
    let mut body = 1u16.to_le_bytes().to_vec();
    body.extend(id.to_le_bytes());
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    Tag::new(code::EXPORT_ASSETS, body)
}

pub fn method(abc: &mut Abc, bytes: &[u8]) -> usize {
    method_with_limits(abc, bytes, 4, 4)
}

/// Adds a method whose body declares explicit stack and register limits. Fixtures whose
/// hand-written bytecode needs a deeper operand stack or more registers use this instead of
/// leaving an illegal `MethodBody`.
pub fn method_with_limits(
    abc: &mut Abc,
    bytes: &[u8],
    max_stack: usize,
    max_regs: usize,
) -> usize {
    let m = abc.methods.len();
    abc.methods.push(MethodInfo {
        param_types: vec![],
        return_type: 0,
        name: 0,
        flags: 0,
        optional: vec![],
        param_names: vec![],
    });
    abc.body_of.push(Some(abc.bodies.len()));
    abc.bodies.push(MethodBody {
        method: m,
        max_stack,
        max_regs,
        init_scope_depth: 0,
        max_scope_depth: 2,
        code: bytes.to_vec(),
        exceptions: vec![],
        traits: vec![],
    });
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen::io::Writer;

    fn root_show_frames(swf: &Swf) -> usize {
        swf.timeline.tags.iter().filter(|t| t.code == code::SHOW_FRAME).count()
    }

    #[test]
    fn method_limits_are_explicit_and_default_to_four() {
        let mut abc = Abc::empty();
        let default = method(&mut abc, &[0x47]);
        assert_eq!((abc.bodies[default].max_stack, abc.bodies[default].max_regs), (4, 4));
        let deep = method_with_limits(&mut abc, &[0x47], 10, 9);
        assert_eq!(abc.bodies[deep].method, deep);
        assert_eq!((abc.bodies[deep].max_stack, abc.bodies[deep].max_regs), (10, 9));
    }

    #[test]
    fn build_swf_keeps_root_frames_and_does_not_count_sprite_frames() {
        // Requested 100 frames: a trailing open frame is closed once, then padded at the root
        // level. A sprite's internal SHOW_FRAME is untouched and not counted.
        let mut inner = Writer::new();
        Tag::new(code::SHOW_FRAME, vec![]).write(&mut inner);
        Tag::new(code::END, vec![]).write(&mut inner);
        let mut sprite_body = 1u16.to_le_bytes().to_vec();
        sprite_body.extend(1u16.to_le_bytes());
        sprite_body.extend_from_slice(&inner.data);
        let swf = build_swf(
            10,
            24.0,
            100,
            vec![Tag::new(code::FILE_ATTRIBUTES, vec![0; 4]), Tag::new(code::DEFINE_SPRITE, sprite_body)],
        );
        assert_eq!(swf.frame_count, 100);
        assert_eq!(swf.timeline.frame_count(), 100);
        assert_eq!(root_show_frames(&swf), 100);
        let sprite = swf.timeline.tags[1].sprite.as_ref().expect("parsed sprite");
        assert_eq!(
            sprite.tags.iter().filter(|t| t.code == code::SHOW_FRAME).count(),
            1,
            "sprite-internal frame delimiter must stay untouched"
        );

        // Existing root frame delimiters are preserved; the header reports the actual root
        // count even when it exceeds the requested minimum.
        let existing = build_swf(
            10,
            24.0,
            1,
            vec![
                Tag::new(code::FILE_ATTRIBUTES, vec![0; 4]),
                Tag::new(code::SHOW_FRAME, vec![]),
                Tag::new(code::SHOW_FRAME, vec![]),
            ],
        );
        assert_eq!(existing.frame_count, 2);
        assert_eq!(root_show_frames(&existing), 2);
        assert_eq!(existing.timeline.frame_count(), 2);

        // An open trailing frame is closed once; a supplied root END is replaced at the tail.
        let trailing = build_swf(
            10,
            24.0,
            1,
            vec![
                Tag::new(code::SHOW_FRAME, vec![]),
                Tag::new(code::FILE_ATTRIBUTES, vec![0; 4]),
            ],
        );
        assert_eq!(trailing.frame_count, 2);
        assert_eq!(root_show_frames(&trailing), 2);
        assert_eq!(trailing.timeline.frame_count(), 2);

        let end_delimited = build_swf(
            10,
            24.0,
            1,
            vec![
                Tag::new(code::FILE_ATTRIBUTES, vec![0; 4]),
                Tag::new(code::SHOW_FRAME, vec![]),
                Tag::new(code::END, vec![]),
            ],
        );
        assert_eq!(end_delimited.frame_count, 1);
        assert_eq!(root_show_frames(&end_delimited), 1);
        assert_eq!(
            end_delimited.timeline.tags.iter().filter(|t| t.code == code::END).count(),
            1
        );
        assert_eq!(end_delimited.timeline.tags.last().unwrap().code, code::END);
    }
}
