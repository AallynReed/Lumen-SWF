//! Byte-exact structured reads of the SWF-level control/metadata tags and raw tag
//! forensics used by the diff, kept internal so the shared `info` and `export::text`
//! renderers keep their established output.

pub(super) mod meta {
    use crate::error::{Error, Result};
    use crate::io::Reader;
    use crate::tags::code::IMPORT_ASSETS2;
    use crate::types::Rgba;

    /// `FILE_ATTRIBUTES` flags word.
    pub(crate) fn file_attributes(r: &mut Reader) -> Result<u32> {
        r.u32()
    }

    /// `SCRIPT_LIMITS`: max recursion depth and timeout in seconds.
    pub(crate) fn script_limits(r: &mut Reader) -> Result<(u16, u16)> {
        Ok((r.u16()?, r.u16()?))
    }

    /// `METADATA`: the raw XML string. Line endings stay as stored; folding CRLF to LF is a
    /// presentation choice of the differ.
    pub(crate) fn metadata(r: &mut Reader) -> Result<String> {
        r.string()
    }

    /// `SET_BACKGROUND_COLOR` as RGB.
    pub(crate) fn background_color(r: &mut Reader) -> Result<Rgba> {
        Rgba::read_rgb(r)
    }

    /// `PROTECT` / `ENABLE_DEBUGGER`: optional password hash.
    pub(crate) fn protect_hash(r: &mut Reader) -> Result<Option<String>> {
        Ok(if r.is_empty() { None } else { Some(r.string()?) })
    }

    /// `ENABLE_DEBUGGER2`: two reserved bytes, then the optional password hash.
    pub(crate) fn debugger2_hash(r: &mut Reader) -> Result<Option<String>> {
        r.skip(2)?;
        protect_hash(r)
    }

    /// `ENABLE_TELEMETRY`: two reserved bytes, then an optional fixed 32-byte digest.
    /// `Some(hex)` (always 64 lowercase hex characters) when the full digest is present, `None`
    /// when the tag only enables it. A shorter tail is an `Err`, so callers can report truncation
    /// rather than a shortened digest; bytes after the fixed digest are not part of it.
    pub(crate) fn telemetry_digest(r: &mut Reader) -> Result<Option<String>> {
        r.skip(2)?;
        match r.remaining() {
            0 => Ok(None),
            n if n >= 32 => Ok(Some(hex(r.bytes(32)?))),
            _ => Err(Error::Eof),
        }
    }

    /// `PRODUCT_INFO`: product id, edition, `(major, minor)` version, build number, and
    /// compile stamp, both 64-bit values read as low word first.
    pub(crate) fn product_info(r: &mut Reader) -> Result<(u32, u32, u8, u8, u64, u64)> {
        let product_id = r.u32()?;
        let edition = r.u32()?;
        let major = r.u8()?;
        let minor = r.u8()?;
        let build = u64::from(r.u32()?) | (u64::from(r.u32()?) << 32);
        let date = u64::from(r.u32()?) | (u64::from(r.u32()?) << 32);
        Ok((product_id, edition, major, minor, build, date))
    }

    /// `DEBUG_ID`: the whole body as hex.
    pub(crate) fn debug_id(body: &[u8]) -> String {
        hex(body)
    }

    /// One `id: name` entry of an id/name list tag.
    #[derive(Debug)]
    pub(crate) struct IdName {
        pub id: u16,
        pub name: String,
    }

    /// The `(count, entries)` of `EXPORT_ASSETS` / `SYMBOL_CLASS`.
    pub(crate) fn id_name_list(r: &mut Reader) -> Result<Vec<IdName>> {
        let count = r.u16()?;
        // Each entry needs at least its two-byte id, so a count larger than the remaining
        // payload cannot be satisfied. Cap the initial reservation accordingly; the parsing
        // loop and error behavior stay identical.
        let capacity = (count as usize).min(r.remaining() / 2);
        let mut entries = Vec::with_capacity(capacity);
        for _ in 0..count {
            let id = r.u16()?;
            let name = r.string()?;
            entries.push(IdName { id, name });
        }
        Ok(entries)
    }

    /// `IMPORT_ASSETS` / `IMPORT_ASSETS2`: the source URL plus its id/name entries.
    ///
    /// Standard `ImportAssets2` carries two reserved bytes (`[1, 0]`) between the URL and the
    /// entry count; Flex/Iggy also emit a digest variant whose second byte is `1`, followed by
    /// a 20-byte SHA-1 digest before the entry count.
    pub(crate) fn import_assets(r: &mut Reader, tag_code: u16) -> Result<(String, Vec<IdName>)> {
        let (url, _, entries) = import_assets_with_digest(r, tag_code)?;
        Ok((url, entries))
    }

    /// `IMPORT_ASSETS` / `IMPORT_ASSETS2` with optional 20-byte SHA-1 digest (when `hasDigest == 1`).
    pub(crate) fn import_assets_with_digest(
        r: &mut Reader,
        tag_code: u16,
    ) -> Result<(String, Option<[u8; 20]>, Vec<IdName>)> {
        let url = r.string()?;
        let mut digest = None;
        if tag_code == IMPORT_ASSETS2 {
            let _download_now = r.u8()?;
            let has_digest = r.u8()?;
            if has_digest > 1 {
                return Err(Error::Other(format!("invalid ImportAssets2 hasDigest {has_digest}")));
            }
            if has_digest == 1 {
                let bytes = r.bytes(20)?;
                let mut sha1 = [0u8; 20];
                sha1.copy_from_slice(bytes);
                digest = Some(sha1);
            }
        }
        Ok((url, digest, id_name_list(r)?))
    }

    /// One named scene or frame label: its zero-based offset or frame number, plus the name.
    pub(crate) type SceneLabel = (u32, String);

    /// `DEFINE_SCENE_AND_FRAME_LABEL_DATA`: zero-based scene offsets and frame numbers with
    /// their names. Display code adds one; that stays the caller's choice.
    pub(crate) fn scene_and_frame_labels(
        r: &mut Reader,
    ) -> Result<(Vec<SceneLabel>, Vec<SceneLabel>)> {
        let scene_count = r.encoded_u32()?;
        let mut scenes = Vec::new();
        for _ in 0..scene_count {
            let offset = r.encoded_u32()?;
            let name = r.string()?;
            scenes.push((offset, name));
        }
        let label_count = r.encoded_u32()?;
        let mut labels = Vec::new();
        for _ in 0..label_count {
            let frame = r.encoded_u32()?;
            let name = r.string()?;
            labels.push((frame, name));
        }
        Ok((scenes, labels))
    }

    /// Lowercase hex, two characters per byte, shared by every digest this module emits.
    pub(crate) fn hex(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for &byte in bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }
}

use crate::io::Reader;
use crate::tags::Tag;
use crate::types::{Rect, Rgba};

use super::digest;

/// Raw-container evidence for an incomplete tag: everything the reader retained about the
/// original tag bytes, not just its body. Two truncated tags with the same body bytes but a
/// different long/short header encoding, declared length, or truncation flag are distinct raw
/// inputs, so `raw_bytes_differ` must see them as different.
pub(super) fn raw_tag_digest(tag: &Tag) -> [u8; 32] {
    let mut bytes = Vec::with_capacity(20 + tag.body.len());
    bytes.extend_from_slice(&tag.code.to_le_bytes());
    bytes.push(u8::from(tag.long_header));
    match tag.declared_len {
        Some(len) => {
            bytes.push(1);
            bytes.extend_from_slice(&len.to_le_bytes());
        }
        None => bytes.push(0),
    }
    // `Tag::error` is diagnostic text derived from the declared length, not a filesystem
    // path; carry its presence (the declared length above is the authoritative value) so
    // wording/path changes in diagnostics cannot make identical bytes hash differently.
    bytes.push(u8::from(tag.error.is_some()));
    bytes.extend_from_slice(&(tag.body.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&tag.body);
    digest::content(&bytes)
}

/// Tags that another part of the diff handles (or the framing `End` tag). Any tag outside this
/// predicate is reported by `diff/swf_meta/swf.rs` as `unknown_tag.<code>` and folded into
/// sprite timeline hashes, even when `tags::tag_name` gives it a display name.
pub(super) fn has_diff_handler(code: u16) -> bool {
    use crate::tags::code::*;
    code == END
        || crate::export::Kind::of(code).is_some()
        || matches!(
            code,
            // Explicit GFx asset handlers in `diff/index.rs`.
            GFX_DEFINE_EXTERNAL_IMAGE
                | GFX_DEFINE_EXTERNAL_IMAGE2
                | GFX_DEFINE_SUB_IMAGE
                | GFX_DEFINE_EXTERNAL_SOUND
                | GFX_DEFINE_EXTERNAL_STREAM_SOUND
                | GFX_DEFINE_COMPACTED_FONT
                // Timeline / display / sound placement.
                | SHOW_FRAME
                | FREE_CHARACTER
                | PLACE_OBJECT
                | PLACE_OBJECT2
                | PLACE_OBJECT3
                | PLACE_OBJECT4
                | REMOVE_OBJECT
                | REMOVE_OBJECT2
                | START_SOUND
                | START_SOUND2
                | VIDEO_FRAME
                | NAME_CHARACTER
                | FRAME_LABEL
                | SET_BACKGROUND_COLOR
                | DEFINE_SCENE_AND_FRAME_LABEL_DATA
                | SET_TAB_INDEX
                // Root SWF metadata and control tags.
                | FILE_ATTRIBUTES
                | SCRIPT_LIMITS
                | METADATA
                | PROTECT
                | ENABLE_DEBUGGER
                | ENABLE_DEBUGGER2
                | ENABLE_TELEMETRY
                | PRODUCT_INFO
                | DEBUG_ID
                | IMPORT_ASSETS
                | IMPORT_ASSETS2
                // Bindings and AS2 script tags handled by other diff modules.
                | EXPORT_ASSETS
                | SYMBOL_CLASS
                | DO_ACTION
                | DO_INIT_ACTION
                // Companion tags, stream blocks, and global JPEG tables.
                | DEFINE_FONT_INFO
                | DEFINE_FONT_INFO2
                | DEFINE_FONT_ALIGN_ZONES
                | DEFINE_FONT_NAME
                | CSM_SETTINGS
                | DEFINE_SCALING_GRID
                | DEFINE_BUTTON_SOUND
                | DEFINE_BUTTON_CXFORM
                | SOUND_STREAM_BLOCK
                | JPEG_TABLES
        )
}

/// Whether no other diff module covers this tag code, so it must be reported directly.
pub(super) fn is_uncovered_tag(code: u16) -> bool {
    !has_diff_handler(code)
}

/// Structured fields of a DefineEditText with the fixed `HasFontClass` layout (FontHeight is
/// read whenever either HasFont or HasFontClass is set). Mirrors the shared `info` field names
/// so asset metadata details stay correct without changing the shared `info` renderer.
pub(super) fn describe_edit_text(tag: &Tag) -> crate::Result<Vec<(String, String)>> {
    let mut r = Reader::new(&tag.body);
    let mut fields = Vec::new();
    fields.push(("Character ID".into(), r.u16()?.to_string()));
    let rect = Rect::read(&mut r)?;
    fields.push((
        "Bounds".into(),
        format!(
            "{} × {} px at ({}, {})",
            rect.width_px(),
            rect.height_px(),
            rect.x_min as f64 / 20.0,
            rect.y_min as f64 / 20.0
        ),
    ));
    let f1 = r.u8()?;
    let f2 = r.u8()?;
    let flag_word = ((f1 as u32) << 8) | f2 as u32;
    let flag_names = [
        (0x4000, "WordWrap"),
        (0x2000, "Multiline"),
        (0x1000, "Password"),
        (0x0800, "ReadOnly"),
        (0x0040, "AutoSize"),
        (0x0010, "NoSelect"),
        (0x0008, "Border"),
        (0x0004, "WasStatic"),
        (0x0002, "HTML"),
        (0x0001, "UseOutlines"),
    ];
    let set: Vec<&str> = flag_names
        .iter()
        .filter(|(mask, _)| flag_word & mask != 0)
        .map(|(_, name)| *name)
        .collect();
    fields.push((
        "Flags".into(),
        if set.is_empty() { "none".to_string() } else { set.join(", ") },
    ));
    let has_font = f1 & 0x01 != 0;
    let has_font_class = f2 & 0x80 != 0;
    if has_font {
        fields.push(("Font ID".into(), r.u16()?.to_string()));
    }
    if has_font_class {
        fields.push(("Font class".into(), r.string()?));
    }
    if has_font || has_font_class {
        fields.push(("Font height".into(), (r.u16()? as f64 / 20.0).to_string()));
    }
    if f1 & 0x04 != 0 {
        fields.push(("Text color".into(), Rgba::read_rgba(&mut r)?.hex()));
    }
    if f1 & 0x02 != 0 {
        fields.push(("Max length".into(), r.u16()?.to_string()));
    }
    if f2 & 0x20 != 0 {
        let align = ["left", "right", "center", "justify"]
            .get(r.u8()? as usize)
            .copied()
            .unwrap_or("?");
        fields.push(("Align".into(), align.to_string()));
        r.skip(8)?;
    }
    fields.push(("Variable".into(), r.string()?));
    if f1 & 0x80 != 0 {
        fields.push(("Initial text".into(), r.string()?));
    }
    Ok(fields)
}

/// The initial text of a DefineEditText, with HTML markup reduced to plain text.
///
/// Uses the diff's fixed EditText field layout (FontHeight is present when either HasFont or
/// HasFontClass is set) without modifying the shared `export::text` renderer.
pub(super) fn edit_text(tag: &Tag) -> crate::Result<String> {
    let (text, html) = edit_text_raw(tag)?;
    Ok(if html {
        crate::export::text::html_to_plain(&text)
    } else {
        text
    })
}

/// The initial text of a DefineEditText as stored, and whether it is HTML.
pub(super) fn edit_text_raw(tag: &Tag) -> crate::Result<(String, bool)> {
    let mut r = Reader::new(&tag.body);
    r.u16()?;
    Rect::read(&mut r)?;
    let f1 = r.u8()?;
    let f2 = r.u8()?;
    let has_font = f1 & 0x01 != 0;
    let has_font_class = f2 & 0x80 != 0;
    if has_font {
        r.u16()?;
    }
    if has_font_class {
        r.string()?;
    }
    if has_font || has_font_class {
        r.u16()?;
    }
    if f1 & 0x04 != 0 {
        r.skip(4)?;
    }
    if f1 & 0x02 != 0 {
        r.u16()?;
    }
    if f2 & 0x20 != 0 {
        r.skip(9)?;
    }
    r.string()?;
    if f1 & 0x80 == 0 {
        return Ok((String::new(), f2 & 0x02 != 0));
    }
    Ok((r.string()?, f2 & 0x02 != 0))
}

#[cfg(test)]
mod tests {
    use super::{edit_text, has_diff_handler, is_uncovered_tag, meta, raw_tag_digest};
    use crate::io::{Reader, Writer};
    use crate::tags::{code, tag_name, Tag};
    use crate::types::Rect;

    #[test]
    fn import_assets_digest_flag_and_unknown_flag() {
        let mut body = b"lib.swf\0".to_vec();
        body.extend([1, 1]);
        body.extend([0xab; 20]);
        body.extend(1u16.to_le_bytes());
        body.extend(7u16.to_le_bytes());
        body.extend(b"Hero\0");
        let mut r = Reader::new(&body);
        let (url, digest, entries) = meta::import_assets_with_digest(&mut r, code::IMPORT_ASSETS2).unwrap();
        assert_eq!(url, "lib.swf");
        assert_eq!(digest, Some([0xab; 20]));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, 7);
        assert_eq!(entries[0].name, "Hero");

        let mut bad = b"lib.swf\0".to_vec();
        bad.extend([1, 2]);
        let mut r = Reader::new(&bad);
        let error = meta::import_assets_with_digest(&mut r, code::IMPORT_ASSETS2).unwrap_err().to_string();
        assert!(error.contains("invalid ImportAssets2 hasDigest 2"), "{error}");
    }

    #[test]
    fn telemetry_digest_is_fixed_at_32_bytes() {
        let mut enabled = vec![0u8; 2];
        let mut r = Reader::new(&enabled);
        assert_eq!(meta::telemetry_digest(&mut r).unwrap(), None);

        enabled.extend((0..32).collect::<Vec<u8>>());
        let mut r = Reader::new(&enabled);
        let parsed = meta::telemetry_digest(&mut r).unwrap().unwrap();
        assert_eq!(parsed.len(), 64);

        let mut short = vec![0u8; 2];
        short.extend(vec![0xbb; 31]);
        let mut r = Reader::new(&short);
        assert!(meta::telemetry_digest(&mut r).is_err());
    }

    #[test]
    fn edit_text_with_only_has_font_class_reads_height_before_var_and_text() {
        let mut w = Writer::new();
        w.u16(7);
        Rect { x_min: 0, x_max: 200, y_min: 0, y_max: 100 }.write(&mut w);
        // f1: HasText (0x80), HasFont = 0
        w.u8(0x80);
        // f2: HasFontClass (0x80)
        w.u8(0x80);
        w.string("MyFontClass");
        w.u16(240); // FontHeight = 12.0 pt
        w.string("myVar");
        w.string("Hello FontClass");
        let tag = Tag::new(code::DEFINE_EDIT_TEXT, w.data);
        assert_eq!(edit_text(&tag).unwrap(), "Hello FontClass");
        let fields = super::describe_edit_text(&tag).unwrap();
        let field = |name: &str| fields.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
        assert_eq!(field("Font class"), Some("MyFontClass"));
        assert_eq!(field("Font height"), Some("12"));
        assert_eq!(field("Variable"), Some("myVar"));
        assert_eq!(field("Initial text"), Some("Hello FontClass"));
    }

    #[test]
    fn raw_tag_digest_includes_header_encoding_and_declared_length() {
        let base = Tag::new(code::DO_ABC2, vec![1, 2, 3]);
        let mut long_header = base.clone();
        long_header.long_header = true;
        assert_ne!(raw_tag_digest(&base), raw_tag_digest(&long_header));

        let mut declared = base.clone();
        declared.declared_len = Some(999);
        declared.error = Some("truncated".into());
        assert_ne!(raw_tag_digest(&base), raw_tag_digest(&declared));

        let mut other_error = declared.clone();
        other_error.error = Some("different wording".into());
        assert_eq!(raw_tag_digest(&declared), raw_tag_digest(&other_error));
    }

    #[test]
    fn scene_and_frame_labels_preserve_u32_max_without_overflow() {
        let mut body = Vec::new();
        body.push(1);
        body.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x0f]);
        body.extend_from_slice(b"S\0");
        body.push(1);
        body.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x0f]);
        body.extend_from_slice(b"L\0");
        let mut r = Reader::new(&body);
        let (scenes, labels) = meta::scene_and_frame_labels(&mut r).unwrap();
        assert_eq!(u64::from(scenes[0].0) + 1, 4_294_967_296);
        assert_eq!(u64::from(labels[0].0) + 1, 4_294_967_296);
    }

    #[test]
    fn unhandled_tag_predicate_covers_named_and_unnamed_gaps() {
        // Every named tag must either have a diff handler or be in the explicit unhandled set.
        let expected_unhandled = [
            25u16,  // PathsArePostScript
            29,     // SyncFrame
            31,     // FreeAll
            38,     // DefineVideo
            42,     // DefineTextFormat
            49,     // GenCommand
            51,     // CharacterSet
            52,     // FontRef
            85,     // PlaceImagePrivate
            code::GFX_EXPORTER_INFO,
            code::GFX_FONT_TEXTURE_INFO,
            code::GFX_DEFINE_EXTERNAL_GRADIENT,
            code::GFX_DEFINE_GRADIENT_MAP,
        ];
        let named: Vec<u16> = (0..=1009).filter(|&c| tag_name(c).is_some()).collect();
        for code in named {
            assert_eq!(
                is_uncovered_tag(code),
                expected_unhandled.contains(&code),
                "tag {code} ({:?})",
                tag_name(code)
            );
        }

        // Representative covered tags from every handler family.
        for covered in [
            code::END,
            code::SHOW_FRAME,
            code::DEFINE_SHAPE,
            code::DEFINE_BITS,
            code::DEFINE_SOUND,
            code::SOUND_STREAM_HEAD,
            code::SOUND_STREAM_HEAD2,
            code::SOUND_STREAM_BLOCK,
            code::JPEG_TABLES,
            code::DEFINE_FONT_INFO,
            code::DEFINE_BUTTON_SOUND,
            code::FILE_ATTRIBUTES,
            code::IMPORT_ASSETS2,
            code::EXPORT_ASSETS,
            code::SYMBOL_CLASS,
            code::DO_ACTION,
            code::DO_INIT_ACTION,
            code::DO_ABC,
            code::DO_ABC2,
            code::GFX_DEFINE_EXTERNAL_IMAGE,
            code::GFX_DEFINE_EXTERNAL_IMAGE2,
            code::GFX_DEFINE_SUB_IMAGE,
            code::GFX_DEFINE_EXTERNAL_SOUND,
            code::GFX_DEFINE_EXTERNAL_STREAM_SOUND,
            code::GFX_DEFINE_COMPACTED_FONT,
            code::SET_BACKGROUND_COLOR,
            code::DEFINE_SCENE_AND_FRAME_LABEL_DATA,
        ] {
            assert!(has_diff_handler(covered), "covered tag {covered}");
            assert!(!is_uncovered_tag(covered), "covered tag {covered}");
        }

        // The specifically reported GFx gaps and unnamed codes are uncovered.
        for uncovered in [
            code::GFX_EXPORTER_INFO,
            code::GFX_FONT_TEXTURE_INFO,
            code::GFX_DEFINE_EXTERNAL_GRADIENT,
            code::GFX_DEFINE_GRADIENT_MAP,
            25,
            38,
            85,
            16,
            27,
            30,
            44,
            47,
            50,
            777,
        ] {
            assert!(is_uncovered_tag(uncovered), "uncovered tag {uncovered}");
        }
    }
}
