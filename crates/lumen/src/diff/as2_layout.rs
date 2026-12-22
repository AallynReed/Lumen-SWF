//! SWF layout readers needed by the diff for AS1/2 script ranges, timeline hashing, and
//! button/clip event headers. Internalized so the shared `action::scripts` output stays
//! unchanged.

use crate::io::Reader;
use crate::tags::code::*;
use crate::tags::Tag;

/// One clip action record of a PlaceObject2/3/4 body: `(flags, key, start, end)`.
pub(super) type ClipActionRec = (u32, u32, usize, usize);

fn key_part(key: u32, file: bool) -> String {
    let k = crate::action::scripts::key_to_string(key);
    if file {
        format!("keyPress {}", crate::names::make_file_name(&k.replace(['<', '>'], "")))
    } else {
        format!("keyPress \"{}\"", crate::diff::names::escape_as(&k))
    }
}

/// BUTTONCONDACTION `getHeader`.
#[allow(dead_code)]
pub(super) fn button_header(flags: u16, key: u32, file: bool) -> String {
    let bit = |n: u32| flags & (1 << (15 - n)) != 0;
    // Bit order: IdleToOverDown, OutDownToIdle, OutDownToOverDown, OverDownToOutDown,
    // OverDownToOverUp, OverUpToOverDown, OverUpToIdle, IdleToOverUp, KeyPress(7), OverDownToIdle.
    let mut ev: Vec<String> = Vec::new();
    if bit(5) {
        ev.push("press".into());
    }
    if bit(4) {
        ev.push("release".into());
    }
    if bit(1) {
        ev.push("releaseOutside".into());
    }
    if bit(7) {
        ev.push("rollOver".into());
    }
    if bit(6) {
        ev.push("rollOut".into());
    }
    if bit(3) || bit(15) {
        ev.push("dragOut".into());
    }
    if bit(2) || bit(0) {
        ev.push("dragOver".into());
    }
    if key > 0 {
        ev.push(key_part(key, file));
    }
    format!("on({})", ev.join(", "))
}

/// CLIPEVENTFLAGS `getHeader`; `flags` holds the 32 flag bits from the high bit down.
#[allow(dead_code)]
pub(super) fn clip_header(flags: u32, key: u32, file: bool) -> String {
    let bit = |n: u32| flags & (1 << (31 - n)) != 0;
    // A record can carry several clip events/conditions at once; collect every set bit
    // instead of keeping only the last or overwriting one family with the other.
    let clip_events: Vec<&str> = [
        (0, "keyUp"),
        (1, "keyDown"),
        (2, "mouseUp"),
        (3, "mouseDown"),
        (4, "mouseMove"),
        (5, "unload"),
        (6, "enterFrame"),
        (7, "load"),
        (15, "data"),
    ]
    .into_iter()
    .filter_map(|(n, name)| bit(n).then_some(name))
    .collect();
    let mut on: Vec<String> = Vec::new();
    for (n, name) in [
        (8, "dragOver"),
        (9, "rollOut"),
        (10, "rollOver"),
        (11, "releaseOutside"),
        (12, "release"),
        (13, "press"),
        (14, "initialize"),
        (21, "construct"),
    ] {
        if bit(n) {
            on.push(name.into());
        }
    }
    if bit(22) {
        on.push(key_part(key, file));
    }
    if bit(23) {
        on.push("dragOut".into());
    }
    let mut parts: Vec<String> = Vec::new();
    if !clip_events.is_empty() {
        parts.push(format!("onClipEvent({})", clip_events.join(", ")));
    }
    if !on.is_empty() {
        parts.push(format!("on({})", on.join(",")));
    }
    let residual = flags & !CLIP_FLAG_MASK;
    if residual != 0 {
        parts.push(format!("unknownFlags(0x{residual:08x})"));
    }
    parts.join(" ")
}

const CLIP_FLAG_MASK: u32 = 0xffff_0700;

fn skip_matrix(r: &mut Reader) -> crate::error::Result<()> {
    r.align();
    for _ in 0..2 {
        if r.bit()? {
            let n = r.ub(5)?;
            r.ub(n * 2)?;
        }
    }
    let n = r.ub(5)?;
    r.ub(n * 2)?;
    r.align();
    Ok(())
}

fn skip_cxform_alpha(r: &mut Reader) -> crate::error::Result<()> {
    r.align();
    let has_add = r.bit()?;
    let has_mult = r.bit()?;
    let n = r.ub(4)?;
    if has_mult {
        r.ub(n * 4)?;
    }
    if has_add {
        r.ub(n * 4)?;
    }
    r.align();
    Ok(())
}

fn clip_flags(r: &mut Reader, version: u8) -> crate::error::Result<u32> {
    let mut f = (r.u8()? as u32) << 24;
    f |= (r.u8()? as u32) << 16;
    if version >= 6 && r.remaining() > 0 {
        f |= ((r.u8()? as u32) << 8) | r.u8()? as u32;
    }
    Ok(f)
}

/// The clip action records of a PlaceObject2/3/4 body as (flags, key, start, end), with the
/// placed character, depth and the offset of AllEventFlags.
pub(super) fn clip_actions(
    tag: &Tag,
    version: u8,
) -> Option<(i32, u16, Vec<ClipActionRec>, usize)> {
    if let Some((character, depth, recs, all_at, _)) = place_layout(tag, version) {
        return Some((character, depth, recs, all_at));
    }
    let mut r = Reader::new(&tag.body);
    let po3 = tag.code == PLACE_OBJECT3 || tag.code == PLACE_OBJECT4;
    let f1 = r.u8().ok()?;
    let f2 = if po3 { r.u8().ok()? } else { 0 };
    let depth = r.u16().ok()?;
    if po3 && (f2 & 0x08 != 0 || (f2 & 0x10 != 0 && f1 & 0x02 != 0)) {
        r.string().ok()?;
    }
    let character = if f1 & 0x02 != 0 { r.u16().ok()? as i32 } else { -1 };
    (f1 & 0x80 == 0).then_some((character, depth, vec![], 0))
}

/// Where a PlaceObject4's AMF3 metadata starts: after its clip actions, if any.
pub(super) fn place_object_amf(tag: &Tag, version: u8) -> Option<&[u8]> {
    if tag.code != PLACE_OBJECT4 {
        return None;
    }
    let (.., end) = place_layout(tag, version)?;
    tag.body.get(end?..).filter(|d| !d.is_empty())
}

#[allow(clippy::type_complexity)]
fn place_layout(
    tag: &Tag,
    version: u8,
) -> Option<(i32, u16, Vec<ClipActionRec>, usize, Option<usize>)> {
    let mut r = Reader::new(&tag.body);
    let po3 = tag.code == PLACE_OBJECT3 || tag.code == PLACE_OBJECT4;
    let f1 = r.u8().ok()?;
    let f2 = if po3 { r.u8().ok()? } else { 0 };
    let depth = r.u16().ok()?;
    let mut character = -1;
    if po3 && (f2 & 0x08 != 0 || (f2 & 0x10 != 0 && f1 & 0x02 != 0)) {
        r.string().ok()?;
    }
    if f1 & 0x02 != 0 {
        character = r.u16().ok()? as i32;
    }
    if f1 & 0x04 != 0 {
        skip_matrix(&mut r).ok()?;
    }
    if f1 & 0x08 != 0 {
        skip_cxform_alpha(&mut r).ok()?;
    }
    if f1 & 0x10 != 0 {
        r.u16().ok()?;
    }
    if f1 & 0x20 != 0 {
        r.string().ok()?;
    }
    if f1 & 0x40 != 0 {
        r.u16().ok()?;
    }
    if po3 {
        if f2 & 0x01 != 0 {
            crate::filters::read_filter_list(&mut r).ok()?;
        }
        if f2 & 0x02 != 0 {
            r.u8().ok()?;
        }
        if f2 & 0x04 != 0 {
            let _ = r.u8();
        }
        if f2 & 0x20 != 0 {
            r.u8().ok()?;
        }
        if f2 & 0x40 != 0 {
            r.u32().ok()?;
        }
    }
    if f1 & 0x80 == 0 {
        return Some((character, depth, vec![], 0, Some(r.pos())));
    }
    r.u16().ok()?;
    let all_at = r.pos();
    clip_flags(&mut r, version).ok()?;
    let mut out = Vec::new();
    let mut end = None;
    while let Ok(flags) = clip_flags(&mut r, version) {
        if flags & CLIP_FLAG_MASK == 0 {
            end = Some(r.pos());
            break;
        }
        let Ok(mut size) = r.u32() else { break };
        let mut key = 0;
        if flags & (1 << (31 - 22)) != 0 {
            let Ok(k) = r.u8() else { break };
            key = k as u32;
            size = size.wrapping_sub(1);
        }
        let start = r.pos();
        let end = start + size as usize;
        if end > tag.body.len() {
            break;
        }
        out.push((flags, key, start, end));
        if r.skip(size as usize).is_err() {
            break;
        }
    }
    Some((character, depth, out, all_at, end))
}

fn skip_button_records(r: &mut Reader, v2: bool) -> crate::error::Result<()> {
    loop {
        let flags = r.u8()?;
        if flags == 0 {
            return Ok(());
        }
        r.u16()?;
        r.u16()?;
        skip_matrix(r)?;
        if v2 {
            skip_cxform_alpha(r)?;
        }
        if v2 && flags & 0x10 != 0 {
            crate::filters::read_filter_list(r)?;
        }
        if v2 && flags & 0x20 != 0 {
            r.u8()?;
        }
    }
}

/// DefineButton2 condition records as (flags, key, start, end).
pub(super) fn button_conds(tag: &Tag) -> Vec<(u16, u32, usize, usize)> {
    let mut r = Reader::new(&tag.body);
    let mut out = Vec::new();
    let ok = (|| -> crate::error::Result<bool> {
        r.u16()?;
        r.u8()?;
        let offset = r.u16()?;
        skip_button_records(&mut r, true)?;
        Ok(offset > 0)
    })();
    if !matches!(ok, Ok(true)) {
        return out;
    }
    while let (Ok(size), Ok(flags)) = (r.u16(), r.u16()) {
        let flags = flags.swap_bytes();
        let key = ((flags >> 1) & 0x7f) as u32;
        let start = r.pos();
        let end = if size == 0 { tag.body.len() } else { (start + size as usize).saturating_sub(4).max(start) };
        if end > tag.body.len() {
            break;
        }
        out.push((flags, key, start, end));
        if size == 0 || r.skip(end - start).is_err() {
            break;
        }
    }
    out
}

pub(super) fn button_actions_start(tag: &Tag) -> Option<usize> {
    let mut r = Reader::new(&tag.body);
    r.u16().ok()?;
    skip_button_records(&mut r, false).ok()?;
    Some(r.pos())
}

#[cfg(test)]
mod tests {
    use super::{clip_header, place_object_amf};
    use crate::io::Writer;
    use crate::tags::{code, Tag};

    #[test]
    fn clip_header_combines_event_families_and_residual_bits() {
        let bit = |n: u32| 1u32 << (31 - n);
        assert_eq!(clip_header(bit(0) | bit(7), 0, false), "onClipEvent(keyUp, load)");
        assert_eq!(clip_header(bit(12) | bit(13), 0, false), "on(release,press)");
        assert_eq!(
            clip_header(bit(0) | bit(13) | bit(22) | 0x0000_8000, b'a' as u32, false),
            "onClipEvent(keyUp) on(press,keyPress \"a\") unknownFlags(0x00008000)"
        );
    }

    #[test]
    fn place_object4_amf_starts_after_clip_actions() {
        let mut w = Writer::new();
        w.u8(0x02);
        w.u8(0x00);
        w.u16(1);
        w.u16(7);
        w.bytes(b"meta");
        let tag = Tag::new(code::PLACE_OBJECT4, w.data.clone());
        assert_eq!(place_object_amf(&tag, 10), Some(&b"meta"[..]));
    }
}
