//! Decoded bitmap comparison and companion validation for the SWF diff.
//!
//! Strict decoding is internalized here so the shared `export::image` and `bundle` paths
//! keep their existing preview/export behavior. Visual PNG rendering lives in a later
//! presentation PR.

use std::io::Cursor;
#[cfg(test)]
use std::path::Path;

use image::{ImageFormat, RgbaImage};

use crate::export::image::{self as bitmap, Format};
use crate::io::Reader;
use crate::tags::code;
use crate::{Error, Result, Swf, Tag};

use super::ImageDiff;

const MAX_LOSSLESS_PIXELS: usize = 67_108_864;

/// How an `IggyExternalImage` resolves its companion `.raw.iggytex` bytes.
#[derive(Debug, Clone, Copy)]
pub(super) enum CompanionSource<'a> {
    /// Legacy fallback: look up in the process-global companion registry.
    Global,
    /// Per-SWF isolated lookup: `Some(bytes)` when bound on this side, `None` when missing
    /// (must never fall back to the global registry).
    Explicit(Option<&'a [u8]>),
}

/// The companion texture filename stored in an external image tag.
pub(super) fn companion_name(ext: &crate::iggy::texture::External) -> String {
    String::from_utf8_lossy(&ext.file_name).into_owned()
}

/// Decode a companion-backed bitmap using an explicitly supplied companion buffer (without
/// consulting the process-global registry) so old/new diff sides cannot cross-contaminate.
pub(super) fn image_for_diff_with(
    ext: &crate::iggy::texture::External,
    texture: Option<&[u8]>,
) -> Result<RgbaImage> {
    let name = companion_name(ext);
    let Some(texture) = texture else {
        return Err(Error::Other(format!(
            "IggyExternalImage: companion .raw.iggytex is missing: {name}"
        )));
    };
    let (ty, offset, format, w, h) = ext.resource;
    if ty != 8 || offset == u32::MAX {
        return Err(Error::Other(format!(
            "IggyExternalImage: companion .raw.iggytex has no decoded texture resource: {name}"
        )));
    }
    crate::iggy::texture::external_image(
        texture,
        (offset, format, w, h),
        (ext.width, ext.height),
        ext.scale,
    )
    .map_err(|e| {
        Error::Other(format!(
            "IggyExternalImage: cannot decode companion .raw.iggytex {name}: {e}"
        ))
    })
}

/// Decode a companion-backed bitmap without substituting preview pixels.
pub(super) fn image_for_diff(ext: &crate::iggy::texture::External) -> Result<RgbaImage> {
    let name = companion_name(ext);
    let texture = crate::iggy::texture::lookup_companion(&name);
    image_for_diff_with(ext, texture.as_deref().map(Vec::as_slice))
}

/// Resolves how an `IggyExternalImage` tag looks up its companion `.raw.iggytex`:
/// when either side of a diff carries explicit per-SWF companions (`isolated`), each side
/// resolves strictly against its own `Swf` without touching the global companion table.
pub(super) fn companion_source<'a>(swf: &'a Swf, tag: &Tag, isolated: bool) -> CompanionSource<'a> {
    if !isolated || tag.code != code::IGGY_EXTERNAL_IMAGE {
        return CompanionSource::Global;
    }
    let bytes = crate::iggy::texture::External::read(&tag.body)
        .ok()
        .and_then(|ext| swf.iggy_companion(&companion_name(&ext)));
    CompanionSource::Explicit(bytes)
}

fn inflate_limited(d: &[u8], limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut decoder = flate2::read::ZlibDecoder::new(d);
    let mut out = Vec::new();
    let max_read = (limit as u64).saturating_add(1);
    decoder
        .by_ref()
        .take(max_read)
        .read_to_end(&mut out)
        .map_err(|e| Error::Other(format!("invalid zlib image data: {e}")))?;
    if out.len() > limit {
        return Err(Error::Other(format!(
            "decompressed image data exceeds {limit} bytes"
        )));
    }
    Ok(out)
}

/// Require a complete zlib stream for comparison. Bytes after the stream are
/// padding and do not affect the decoded pixels.
fn inflate_exact(d: &[u8], expected: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(expected + 1);
    let mut decoder = flate2::Decompress::new(true);
    let status = decoder
        .decompress_vec(d, &mut out, flate2::FlushDecompress::Finish)
        .map_err(|e| Error::Other(format!("invalid zlib image data: {e}")))?;
    if status != flate2::Status::StreamEnd || out.len() != expected {
        return Err(Error::Other(format!(
            "invalid lossless image stream: expected {expected} bytes, got {} ({status:?})",
            out.len()
        )));
    }
    Ok(out)
}

fn encoded(d: &[u8]) -> (Format, Vec<u8>) {
    match bitmap::sniff(d) {
        Some(Format::Jpeg) | None => (Format::Jpeg, bitmap::fix_jpeg(d)),
        Some(f) => (f, d.to_vec()),
    }
}

fn decode_encoded(fmt: Format, bytes: &[u8]) -> Result<RgbaImage> {
    if fmt == Format::Jxr {
        return Err(Error::Other("JPEG XR images can only be exported as-is".into()));
    }
    let img = image::load_from_memory(bytes).map_err(|e| Error::Other(e.to_string()))?;
    Ok(img.to_rgba8())
}

fn unpremultiply(c: u8, a: u8) -> u8 {
    if a == 0 {
        if c == 0 {
            0
        } else {
            255
        }
    } else {
        ((c as u32 * 255) / a as u32).min(255) as u8
    }
}

fn straight(c: [u8; 4], premultiplied: bool) -> [u8; 4] {
    if !premultiplied || c[3] == 255 {
        return c;
    }
    [unpremultiply(c[0], c[3]), unpremultiply(c[1], c[3]), unpremultiply(c[2], c[3]), c[3]]
}

fn lossless_strict(r: &mut Reader, alpha: bool) -> Result<RgbaImage> {
    let format = r.u8()?;
    if !matches!(format, 3..=5) {
        return Err(Error::Other(format!("unknown lossless bitmap format {format}")));
    }
    let w = r.u16()? as usize;
    let h = r.u16()? as usize;
    let colors = if format == 3 { r.u8()? as usize + 1 } else { 0 };
    if w * h > MAX_LOSSLESS_PIXELS {
        return Err(Error::Other(format!(
            "lossless bitmap exceeds {MAX_LOSSLESS_PIXELS} pixels: {w}x{h}"
        )));
    }
    let entry = if alpha { 4 } else { 3 };
    let table = colors * entry;
    let stride = match format {
        3 => (w + 3) & !3,
        4 => (w * 2 + 3) & !3,
        _ => w * 4,
    };
    let data = inflate_exact(r.rest(), table + h * stride)?;
    let mut img = RgbaImage::new(w as u32, h as u32);
    let px = |i: usize| data.get(i).copied().unwrap_or(0);
    match format {
        3 => {
            for y in 0..h {
                for x in 0..w {
                    let idx = px(table + y * stride + x) as usize;
                    let c = if idx < colors {
                        let o = idx * entry;
                        [px(o), px(o + 1), px(o + 2), if alpha { px(o + 3) } else { 255 }]
                    } else {
                        [0, 0, 0, 0]
                    };
                    img.put_pixel(x as u32, y as u32, image::Rgba(straight(c, alpha)));
                }
            }
        }
        4 => {
            for y in 0..h {
                for x in 0..w {
                    let o = y * stride + x * 2;
                    let v = ((px(o) as u16) << 8) | px(o + 1) as u16;
                    let s = |c: u16| ((c & 0x1f) << 3 | (c & 0x1f) >> 2) as u8;
                    img.put_pixel(
                        x as u32,
                        y as u32,
                        image::Rgba([s(v >> 10), s(v >> 5), s(v), 255]),
                    );
                }
            }
        }
        _ => {
            for y in 0..h {
                for x in 0..w {
                    let o = (y * w + x) * 4;
                    let c = [px(o + 1), px(o + 2), px(o + 3), if alpha { px(o) } else { 255 }];
                    img.put_pixel(x as u32, y as u32, image::Rgba(straight(c, alpha)));
                }
            }
        }
    }
    Ok(img)
}

/// Strict decode used for diff pixel comparison: bounded alpha/lossless streams, explicit
/// errors for truncated payloads or out-of-bounds JPEG alpha offsets, and isolated companion
/// resolution. Mirrors `Bitmap::read_for_diff_with_companion` + `pixels` without changing the
/// shared preview/export decoder.
pub(super) fn read_for_diff_with_companion(
    tag: &Tag,
    jpeg_tables: Option<&[u8]>,
    companion: CompanionSource<'_>,
) -> Result<RgbaImage> {
    if tag.code == code::IGGY_EXTERNAL_IMAGE {
        let ext = crate::iggy::texture::External::read(&tag.body)?;
        if !ext.replacement.is_empty() {
            let (fmt, bytes) = encoded(&ext.replacement);
            return decode_encoded(fmt, &bytes);
        }
        return match companion {
            CompanionSource::Global => image_for_diff(&ext),
            CompanionSource::Explicit(bytes) => image_for_diff_with(&ext, bytes),
        };
    }
    let mut r = Reader::new(&tag.body);
    let _id = r.u16()?;
    match tag.code {
        code::DEFINE_BITS => {
            let mut data = jpeg_tables.unwrap_or(&[]).to_vec();
            data.extend_from_slice(r.rest());
            let (fmt, bytes) = encoded(&data);
            decode_encoded(fmt, &bytes)
        }
        code::DEFINE_BITS_JPEG2 => {
            let (fmt, bytes) = encoded(r.rest());
            decode_encoded(fmt, &bytes)
        }
        code::DEFINE_BITS_JPEG3 | code::DEFINE_BITS_JPEG4 => {
            let alpha_offset = r.u32()? as usize;
            if tag.code == code::DEFINE_BITS_JPEG4 {
                r.u16()?;
            }
            let rest = r.rest();
            if alpha_offset > rest.len() {
                return Err(Error::Other(format!(
                    "JPEG alpha offset {alpha_offset} exceeds image payload ({} bytes)",
                    rest.len()
                )));
            }
            let (img, alpha) = rest.split_at(alpha_offset);
            let (fmt, bytes) = encoded(img);
            let alpha = if fmt == Format::Jpeg && !alpha.is_empty() {
                let dimensions =
                    image::ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Jpeg)
                        .into_dimensions();
                match dimensions {
                    Ok((w, h)) => {
                        let pixels = u64::from(w) * u64::from(h);
                        if pixels > MAX_LOSSLESS_PIXELS as u64 {
                            return Err(Error::Other(format!(
                                "JPEG alpha bitmap exceeds {MAX_LOSSLESS_PIXELS} pixels: {w}x{h}"
                            )));
                        }
                        let expected = pixels as usize;
                        let inflated = inflate_limited(alpha, expected)?;
                        if inflated.len() != expected {
                            return Err(Error::Other(format!(
                                "JPEG alpha bitmap truncated: expected {expected} bytes for {w}x{h}, got {}",
                                inflated.len()
                            )));
                        }
                        Some(inflated)
                    }
                    Err(e) => {
                        return Err(Error::Other(format!("invalid JPEG image data: {e}")));
                    }
                }
            } else {
                None
            };
            let mut decoded = decode_encoded(fmt, &bytes)?;
            if let Some(alpha) = &alpha {
                let expected = (decoded.width() as usize)
                    .checked_mul(decoded.height() as usize)
                    .ok_or_else(|| Error::Other("JPEG dimensions overflow".into()))?;
                if alpha.len() != expected {
                    return Err(Error::Other(format!(
                        "JPEG alpha bitmap truncated: expected {expected} bytes for {}x{}, got {}",
                        decoded.width(),
                        decoded.height(),
                        alpha.len()
                    )));
                }
                for (px, &a) in decoded.pixels_mut().zip(alpha.iter()) {
                    // Colour channels of JPEG3 data are premultiplied by the separate alpha.
                    for c in &mut px.0[..3] {
                        *c = unpremultiply(*c, a);
                    }
                    px.0[3] = a;
                }
            }
            Ok(decoded)
        }
        code::DEFINE_BITS_LOSSLESS | code::DEFINE_BITS_LOSSLESS2 => {
            lossless_strict(&mut r, tag.code == code::DEFINE_BITS_LOSSLESS2)
        }
        _ => Err(Error::Other(format!("{} is not an image tag", tag.name()))),
    }
}

/// Decodes both payloads and compares them pixel by pixel. The caller reaches this only
/// after the two encoded byte streams compared unequal, so `pixel_equal` means the change
/// was a pure re-encode. `JPEG XR` (and any other undecodable payload) is an error: the
/// caller records a warning and leaves the image comparison out.
pub(super) fn compare_images(
    old: &Tag,
    old_jpeg_tables: Option<&[u8]>,
    old_companion: CompanionSource<'_>,
    new: &Tag,
    new_jpeg_tables: Option<&[u8]>,
    new_companion: CompanionSource<'_>,
) -> Result<ImageDiff> {
    let old_image = read_for_diff_with_companion(old, old_jpeg_tables, old_companion)?;
    let new_image = read_for_diff_with_companion(new, new_jpeg_tables, new_companion)?;
    let old_dimensions = old_image.dimensions();
    let new_dimensions = new_image.dimensions();
    let pixel_equal = old_dimensions == new_dimensions && old_image.as_raw() == new_image.as_raw();
    let (changed_pixels, total_pixels, changed_ratio_bps) = if old_dimensions == new_dimensions {
        let total = u64::from(old_dimensions.0) * u64::from(old_dimensions.1);
        let changed = old_image
            .as_raw()
            .chunks(4)
            .zip(new_image.as_raw().chunks(4))
            .filter(|(old, new)| old != new)
            .count() as u64;
        let ratio = if total == 0 {
            0
        } else {
            ((u128::from(changed) * 10_000 + u128::from(total) / 2) / u128::from(total)) as u16
        };
        (Some(changed), Some(total), Some(ratio))
    } else {
        // Different sizes have no pixel-to-pixel correspondence to count.
        (None, None, None)
    };
    Ok(ImageDiff {
        old_dimensions,
        new_dimensions,
        pixel_equal,
        changed_pixels,
        total_pixels,
        changed_ratio_bps,
    })
}

/// A companion filename is only accepted as a single normal component, never a path.
#[cfg(test)]
fn is_plain_file_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(std::path::Component::Normal(_))) && parts.next().is_none()
}

/// Converts an Iggy file to its SWF and binds the sidecar `.raw.iggytex` directly to it.
/// Unlike `bundle::open`, the companion is never registered in the process-global table; a
/// missing, unreadable or unsafe sidecar name marks the SWF isolated so diff and later
/// visual export cannot fall back to an unrelated global texture.
#[cfg(test)]
pub(super) fn open_iggy_swf(path: &Path, data: &[u8]) -> Result<Swf> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let file = crate::iggy::file::IggyFile::read(data, name.as_deref())?;
    let mut swf = crate::iggy::to_swf::to_swf(&file)?;
    let companion_name = &file.swf.texture_resource_name;
    if is_plain_file_name(companion_name) {
        let companion = path.with_file_name(companion_name);
        if let Ok(t) = std::fs::read(&companion) {
            swf.attach_iggy_companion(companion_name, t);
            return Ok(swf);
        }
    }
    swf.isolate_iggy_companions();
    Ok(swf)
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use image::{ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

    use super::{open_iggy_swf, read_for_diff_with_companion, CompanionSource};
    use crate::diff::{diff_swfs, render_visual_diffs, write_unified};
    use crate::diff::{AssetChange, DiffOptions, DiffReport, RenderOptions};
    use crate::export::Kind;
    use crate::io::Writer;
    use crate::tags::code::{
        DEFINE_BITS_JPEG3, DEFINE_BITS_JPEG4, DEFINE_BITS_LOSSLESS, DEFINE_BITS_LOSSLESS2,
        IGGY_EXTERNAL_IMAGE,
    };
    use crate::tags::code;
    use crate::types::Rect;
    use crate::{Compression, SaveOptions, Swf, Tag};

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn error_text<T>(result: crate::Result<T>) -> String {
        match result {
            Ok(_) => panic!("expected decoding to fail"),
            Err(error) => error.to_string(),
        }
    }

    fn lossless_body(format: u8, w: u16, h: u16, colors: usize, data: Vec<u8>) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(format);
        body.extend_from_slice(&w.to_le_bytes());
        body.extend_from_slice(&h.to_le_bytes());
        if format == 3 {
            body.push((colors - 1) as u8);
        }
        body.extend_from_slice(&data);
        body
    }

    fn external_tag(id: u16, file_name: &str, replacement: Vec<u8>) -> Tag {
        let mut w = Writer::new();
        w.u8(1);
        w.u16(id);
        w.u16(1);
        w.u16(1);
        w.bytes(&[0, 0, 0]);
        w.u32(4);
        for v in [1.0f32, 1.0, 0.0, 0.0] {
            w.u32(v.to_bits());
        }
        w.bytes(file_name.as_bytes());
        w.u8(0);
        w.u8(8);
        w.u32(0);
        w.u16(0);
        w.u16(1);
        w.u16(1);
        w.u32(replacement.len() as u32);
        w.bytes(&replacement);
        Tag::new(IGGY_EXTERNAL_IMAGE, w.data)
    }

    fn jpeg_bytes(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        RgbImage::from_pixel(w, h, Rgb(rgb))
            .write_to(&mut out, ImageFormat::Jpeg)
            .unwrap();
        out.into_inner()
    }

    fn jpeg_alpha_tag(code: u16, id: u16, img: &[u8], alpha: &[u8]) -> Tag {
        let mut body = Vec::new();
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(img.len() as u32).to_le_bytes());
        if code == DEFINE_BITS_JPEG4 {
            body.extend_from_slice(&0u16.to_le_bytes());
        }
        body.extend_from_slice(img);
        body.extend_from_slice(alpha);
        Tag::new(code, body)
    }

    #[test]
    fn lossless_enforces_the_pixel_limit_before_decompression() {
        for format in [3, 4, 5] {
            let body = lossless_body(format, 8193, 8192, 1, vec![0xff]);
            let error = decode_single(
                Tag::new(DEFINE_BITS_LOSSLESS, {
                    let mut b = vec![1, 0];
                    b.extend_from_slice(&body);
                    b
                }),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("67108864"), "format {format}: {error}");
        }
        let body = lossless_body(5, 1, 1, 1, zlib(&[0; 4]));
        let mut full = vec![1, 0];
        full.extend_from_slice(&body);
        assert_eq!(
            decode_single(Tag::new(DEFINE_BITS_LOSSLESS, full), None)
                .unwrap()
                .dimensions(),
            (1, 1)
        );
    }

    fn decode_single(tag: Tag, tables: Option<&[u8]>) -> crate::Result<RgbaImage> {
        read_for_diff_with_companion(&tag, tables, CompanionSource::Global)
    }

    #[test]
    fn external_read_for_diff_propagates_companion_errors() {
        let tag = external_tag(8, "lumen-export-test-missing.raw.iggytex", Vec::new());
        let error = decode_single(tag, None).unwrap_err().to_string();
        assert!(error.contains("companion .raw.iggytex is missing"), "{error}");

        crate::iggy::texture::register_companion("lumen-export-test-corrupt.raw.iggytex", vec![1, 2]);
        let tag = external_tag(8, "lumen-export-test-corrupt.raw.iggytex", Vec::new());
        let error = decode_single(tag, None).unwrap_err().to_string();
        assert!(error.contains("cannot decode companion .raw.iggytex"), "{error}");
    }

    #[test]
    fn external_replacement_works_without_a_companion() {
        let mut png = Cursor::new(Vec::new());
        RgbaImage::from_pixel(1, 1, Rgba([40, 50, 60, 255]))
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let tag = external_tag(8, "replacement-missing.raw.iggytex", png.into_inner());
        let pixels = decode_single(tag, None).unwrap();
        assert_eq!(pixels.get_pixel(0, 0).0, [40, 50, 60, 255]);
    }

    #[test]
    fn lossless_rejects_unknown_format_before_decompression_or_allocation() {
        let bomb = zlib(&vec![0u8; 256 * 1024]);
        for format in [0, 2, 6, 99] {
            let mut body = vec![1, 0];
            body.extend_from_slice(&lossless_body(format, 8192, 8192, 1, bomb.clone()));
            let error = error_text(decode_single(Tag::new(DEFINE_BITS_LOSSLESS, body), None));
            assert!(
                error.contains(&format!("unknown lossless bitmap format {format}")),
                "format {format}: {error}"
            );
        }
    }

    #[test]
    fn lossless_diff_requires_padded_rows_and_a_complete_stream() {
        // Three pixels per row, two rows, two palette entries for format 3.
        for (format, alpha, size) in [(3, false, 14), (3, true, 16), (4, false, 16), (5, true, 24)] {
            let complete = {
                let mut body = vec![1, 0];
                body.extend(lossless_body(format, 3, 2, 2, zlib(&vec![0; size])));
                Tag::new(if alpha { DEFINE_BITS_LOSSLESS2 } else { DEFINE_BITS_LOSSLESS }, body)
            };
            decode_single(complete.clone(), None).unwrap();

            let mut truncated_body = vec![1, 0];
            truncated_body.extend(lossless_body(format, 3, 2, 2, zlib(&vec![0; size - 1])));
            let short =
                Tag::new(if alpha { DEFINE_BITS_LOSSLESS2 } else { DEFINE_BITS_LOSSLESS }, truncated_body);
            assert!(decode_single(short, None).is_err());
        }
    }

    #[test]
    fn jpeg3_and_jpeg4_bound_and_validate_alpha_streams() {
        let jpeg = jpeg_bytes(2, 2, [100, 120, 140]);
        let valid_alpha = zlib(&[255, 128, 64, 0]);
        let over_by_one = zlib(&[255; 5]);
        let alpha_bomb = zlib(&vec![0u8; 1024 * 1024]);
        let malformed_alpha = [0xff, 0x00, 0x01, 0x02];

        for code in [DEFINE_BITS_JPEG3, DEFINE_BITS_JPEG4] {
            let ok_tag = jpeg_alpha_tag(code, 3, &jpeg, &valid_alpha);
            let pixels = decode_single(ok_tag, None).unwrap();
            assert_eq!(pixels.dimensions(), (2, 2));
            assert_eq!(
                pixels.pixels().map(|p| p.0[3]).collect::<Vec<_>>(),
                vec![255, 128, 64, 0]
            );

            let bad_tag = jpeg_alpha_tag(code, 3, &jpeg, &malformed_alpha);
            let error = error_text(decode_single(bad_tag, None));
            assert!(error.contains("invalid zlib image data"), "{error}");

            for over in [&over_by_one, &alpha_bomb] {
                let over_tag = jpeg_alpha_tag(code, 3, &jpeg, over);
                let error = error_text(decode_single(over_tag, None));
                assert!(error.contains("exceeds 4 bytes"), "{error}");
            }

            for short in [zlib(&[]), zlib(&[255, 128])] {
                let short_tag = jpeg_alpha_tag(code, 3, &jpeg, &short);
                let error = error_text(decode_single(short_tag, None));
                assert!(error.contains("truncated"), "{error}");
            }
        }
    }

    fn lossless2(id: u16, pixels: &[[u8; 4]], width: u16, height: u16) -> Tag {
        let mut raw = Vec::with_capacity(pixels.len() * 4);
        for [r, g, b, a] in pixels {
            raw.extend_from_slice(&[*a, *r, *g, *b]);
        }
        let mut body = id.to_le_bytes().to_vec();
        body.push(5);
        body.extend_from_slice(&width.to_le_bytes());
        body.extend_from_slice(&height.to_le_bytes());
        body.extend_from_slice(&zlib(&raw));
        Tag::new(code::DEFINE_BITS_LOSSLESS2, body)
    }

    fn movie(tags: Vec<Tag>, frame_rate: f32) -> Swf {
        let mut tags = tags;
        tags.extend([Tag::new(code::SHOW_FRAME, vec![]), Tag::new(code::END, vec![])]);
        let bytes = Swf::new(
            10,
            Rect { x_min: 0, x_max: 800, y_min: 0, y_max: 600 },
            frame_rate,
            100,
            tags,
        )
        .save(&SaveOptions { compression: Compression::None, encrypt: false })
        .unwrap();
        Swf::parse(&bytes).unwrap()
    }

    fn run(old: &Swf, new: &Swf) -> DiffReport {
        diff_swfs(old, new, &DiffOptions::default()).unwrap()
    }

    fn image_of(report: &DiffReport) -> &crate::diff::ImageDiff {
        let asset = report
            .assets
            .iter()
            .find(|asset| asset.kind == Kind::Images)
            .unwrap_or_else(|| panic!("single image asset: {report:#?}"));
        let AssetChange::Modified { image: Some(image), .. } = &asset.change else {
            panic!("decoded image comparison: {report:#?}");
        };
        image
    }

    #[test]
    fn changed_pixels_are_counted_with_equal_dimensions() {
        let old = movie(vec![lossless2(2, &[[10, 20, 30, 255], [1, 2, 3, 255]], 2, 1)], 24.0);
        let new = movie(vec![lossless2(2, &[[10, 20, 30, 255], [4, 5, 6, 255]], 2, 1)], 24.0);
        let report = run(&old, &new);
        let image = image_of(&report);
        assert_eq!(image.old_dimensions, (2, 1), "{report:#?}");
        assert_eq!(image.new_dimensions, (2, 1), "{report:#?}");
        assert!(!image.pixel_equal, "{report:#?}");
        assert_eq!(image.changed_pixels, Some(1), "{report:#?}");
        assert_eq!(image.total_pixels, Some(2), "{report:#?}");
        assert_eq!(image.changed_ratio_bps, Some(5_000), "{report:#?}");
        assert_eq!(
            render_visual_diffs(&old, &new, &report).len(),
            1,
            "{report:#?}"
        );

        let mut text = Vec::new();
        write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.contains("image: 2x1 (1/2 pixels changed, 50.00%)"),
            "{text}"
        );
    }

    #[test]
    fn equal_pixels_from_different_encoded_bytes_are_pixel_equal() {
        let pixels = [[10, 20, 30, 255], [40, 50, 60, 128]];
        let old = movie(vec![lossless2(2, &pixels, 2, 1)], 24.0);
        let mut tag = lossless2(2, &pixels, 2, 1);
        tag.body.extend_from_slice(&[0, 0]);
        let new = movie(vec![tag], 24.0);
        let report = run(&old, &new);
        let image = image_of(&report);
        assert!(image.pixel_equal, "{report:#?}");
        assert_eq!(image.changed_pixels, Some(0), "{report:#?}");
        assert_eq!(image.changed_ratio_bps, Some(0), "{report:#?}");
        assert!(
            render_visual_diffs(&old, &new, &report).is_empty(),
            "{report:#?}"
        );
        let mut text = Vec::new();
        write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("image: 2x1 (pixels identical)"), "{text}");
    }

    #[test]
    fn a_short_lossless_row_never_compares_equal_by_zero_fill() {
        let bitmap = |data: &[u8]| {
            let mut body = 2u16.to_le_bytes().to_vec();
            body.push(5);
            body.extend_from_slice(&1u16.to_le_bytes());
            body.extend_from_slice(&1u16.to_le_bytes());
            body.extend_from_slice(&zlib(data));
            movie(vec![Tag::new(DEFINE_BITS_LOSSLESS2, body)], 24.0)
        };
        let complete = bitmap(&[255, 10, 20, 0]);
        let short = bitmap(&[255, 10, 20]);
        let shorter = bitmap(&[255, 10]);
        for (old, new) in [(&complete, &short), (&short, &complete), (&short, &shorter)] {
            let report = run(old, new);
            assert!(
                report.warnings.iter().any(|w| w.contains("image pixels unavailable")),
                "{report:#?}"
            );
            assert!(matches!(&report.assets[0].change, AssetChange::Modified { image: None, .. }));
            assert!(render_visual_diffs(old, new, &report).is_empty());
        }
    }

    #[test]
    fn different_dimensions_report_no_pixel_counts() {
        let old = movie(vec![lossless2(2, &[[1, 2, 3, 255]], 1, 1)], 24.0);
        let new = movie(vec![lossless2(2, &[[1, 2, 3, 255], [4, 5, 6, 255]], 2, 1)], 24.0);
        let report = run(&old, &new);
        let image = image_of(&report);
        assert_eq!(image.old_dimensions, (1, 1), "{report:#?}");
        assert_eq!(image.new_dimensions, (2, 1), "{report:#?}");
        assert_eq!(image.changed_pixels, None, "{report:#?}");
        let mut text = Vec::new();
        write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.contains("image: 1x1 -> 2x1 (dimensions changed)"),
            "{text}"
        );
    }

    #[test]
    fn missing_iggy_companions_cannot_compare_equal_via_preview_pixels() {
        let external = |name: &str| {
            let mut body = vec![1, 2, 0, 1, 0, 1, 0];
            body.resize(30, 0);
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0]);
            movie(vec![Tag::new(code::IGGY_EXTERNAL_IMAGE, body)], 24.0)
        };
        let old = external("missing-old.raw.iggytex");
        let new = external("missing-new.raw.iggytex");
        let report = run(&old, &new);
        assert!(report.warnings.iter().any(|w| w.contains("iggytex")), "{report:#?}");
        assert!(matches!(report.assets[0].change, AssetChange::Modified { image: None, .. }));
        assert!(render_visual_diffs(&old, &new, &report).is_empty());
    }

    #[test]
    fn per_swf_iggy_companions_do_not_cross_contaminate() {
        let external_tag = |name: &str| {
            let mut body = vec![1, 2, 0, 1, 0, 1, 0];
            body.resize(30, 0);
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0]);
            Tag::new(code::IGGY_EXTERNAL_IMAGE, body)
        };
        let mut old = movie(vec![external_tag("shared_hud.raw.iggytex")], 24.0);
        let mut new = movie(vec![external_tag("shared_hud.raw.iggytex")], 24.0);
        old.attach_iggy_companion("shared_hud.raw.iggytex", vec![10, 20, 30, 255]);
        new.attach_iggy_companion("shared_hud.raw.iggytex", vec![90, 80, 70, 255]);

        let report = run(&old, &new);
        let image = image_of(&report);
        assert_eq!(image.old_dimensions, (1, 1));
        assert_eq!(image.new_dimensions, (1, 1));
        assert!(!image.pixel_equal);
        assert_eq!(image.changed_pixels, Some(1));
        assert_eq!(image.total_pixels, Some(1));

        let visuals = render_visual_diffs(&old, &new, &report);
        assert_eq!(visuals.len(), 1);
        let old_px = image::load_from_memory(&visuals[0].old_png).unwrap().to_rgba8();
        let new_px = image::load_from_memory(&visuals[0].new_png).unwrap().to_rgba8();
        assert_eq!(old_px.get_pixel(0, 0).0, [10, 20, 30, 255]);
        assert_eq!(new_px.get_pixel(0, 0).0, [90, 80, 70, 255]);

        // If the new side is missing its companion, it must NOT silently reuse the old side's
        // or global companion.
        crate::iggy::texture::register_companion("shared_hud.raw.iggytex", vec![10, 20, 30, 255]);
        let missing_new = movie(vec![external_tag("shared_hud.raw.iggytex")], 24.0);
        let missing_report = run(&old, &missing_new);
        assert!(missing_report.warnings.iter().any(|w| w.contains("iggytex")), "{missing_report:#?}");
        assert!(matches!(missing_report.assets[0].change, AssetChange::Modified { image: None, .. }));
        assert!(render_visual_diffs(&old, &missing_new, &missing_report).is_empty());
    }

    #[test]
    fn open_iggy_swf_uses_each_side_companion_and_missing_is_not_global_fallback() {
        let mut body = vec![1, 2, 0, 1, 0, 1, 0];
        body.resize(30, 0);
        body.extend_from_slice(b"movie.raw.iggytex");
        body.extend_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0]);
        let swf = Swf::new(
            10,
            Rect { x_min: 0, x_max: 800, y_min: 0, y_max: 600 },
            24.0,
            1,
            vec![Tag::new(code::IGGY_EXTERNAL_IMAGE, body), Tag::new(code::END, vec![])],
        );
        let (mut iggy, warnings) =
            crate::iggy::from_swf::create(&swf, crate::iggy::file::Variant::X64, "movie.swf").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let iggy = iggy.save().unwrap();

        let root = std::env::temp_dir().join(format!("lumen-open-iggy-diff-{}", std::process::id()));
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        let missing_dir = root.join("missing");
        for d in [&old_dir, &new_dir, &missing_dir] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("movie.iggy"), &iggy).unwrap();
        }
        std::fs::write(old_dir.join("movie.raw.iggytex"), [10, 20, 30, 255]).unwrap();
        std::fs::write(new_dir.join("movie.raw.iggytex"), [90, 80, 70, 255]).unwrap();

        let old = open_iggy_swf(&old_dir.join("movie.iggy"), &iggy).unwrap();
        let new = open_iggy_swf(&new_dir.join("movie.iggy"), &iggy).unwrap();
        assert_eq!(old.iggy_companion("movie.raw.iggytex"), Some(&[10, 20, 30, 255][..]));
        assert_eq!(new.iggy_companion("movie.raw.iggytex"), Some(&[90, 80, 70, 255][..]));

        let report = run(&old, &new);
        let image = image_of(&report);
        assert!(!image.pixel_equal);
        assert_eq!(image.changed_pixels, Some(1));
        let visuals = render_visual_diffs(&old, &new, &report);
        assert_eq!(visuals.len(), 1);
        let old_px = image::load_from_memory(&visuals[0].old_png).unwrap().to_rgba8();
        let new_px = image::load_from_memory(&visuals[0].new_png).unwrap().to_rgba8();
        assert_eq!(old_px.get_pixel(0, 0).0, [10, 20, 30, 255]);
        assert_eq!(new_px.get_pixel(0, 0).0, [90, 80, 70, 255]);

        // A registered global texture must not satisfy a missing sidecar.
        crate::iggy::texture::register_companion("movie.raw.iggytex", vec![10, 20, 30, 255]);
        let missing = open_iggy_swf(&missing_dir.join("movie.iggy"), &iggy).unwrap();
        assert!(missing.has_iggy_companions());
        assert!(missing.iggy_companion("movie.raw.iggytex").is_none());
        let missing_report = run(&old, &missing);
        assert!(missing_report.warnings.iter().any(|w| w.contains("iggytex")), "{missing_report:#?}");
        assert!(matches!(missing_report.assets[0].change, AssetChange::Modified { image: None, .. }));
        assert!(render_visual_diffs(&old, &missing, &missing_report).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn jpeg3_and_jpeg4_out_of_bounds_alpha_offset_marks_diff_image_unavailable() {
        let jpeg = jpeg_bytes(1, 1, [100, 110, 120]);
        let valid_alpha = zlib(&[255]);

        for tag_code in [DEFINE_BITS_JPEG3, DEFINE_BITS_JPEG4] {
            let mut ok_body = 2u16.to_le_bytes().to_vec();
            ok_body.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
            if tag_code == DEFINE_BITS_JPEG4 {
                ok_body.extend_from_slice(&0u16.to_le_bytes());
            }
            ok_body.extend_from_slice(&jpeg);
            ok_body.extend_from_slice(&valid_alpha);

            let mut oob_body = 2u16.to_le_bytes().to_vec();
            oob_body.extend_from_slice(&((jpeg.len() as u32) + 10).to_le_bytes());
            if tag_code == DEFINE_BITS_JPEG4 {
                oob_body.extend_from_slice(&0u16.to_le_bytes());
            }
            oob_body.extend_from_slice(&jpeg);

            let old = movie(vec![Tag::new(tag_code, ok_body)], 24.0);
            let new = movie(vec![Tag::new(tag_code, oob_body)], 24.0);
            let report = run(&old, &new);
            assert!(
                report.warnings.iter().any(|w| w.contains("JPEG alpha offset")),
                "code {tag_code}: {report:#?}"
            );
            assert!(
                matches!(report.assets[0].change, AssetChange::Modified { image: None, .. }),
                "code {tag_code}: {report:#?}"
            );
            assert!(render_visual_diffs(&old, &new, &report).is_empty());
        }
    }

    #[test]
    fn companion_filename_helper_rejects_paths() {
        assert!(super::is_plain_file_name("movie.raw.iggytex"));
        for bad in ["", ".", "..", "../escape.raw.iggytex", "sub/escape.raw.iggytex", "/abs.raw.iggytex"] {
            assert!(!super::is_plain_file_name(bad), "{bad:?} must be rejected");
        }
    }

}
