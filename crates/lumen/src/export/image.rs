//! Bitmap tags: DefineBits (+JPEGTables), DefineBitsJPEG2/3/4 and DefineBitsLossless/2.

use std::io::{Cursor, Read};

use image::{ImageFormat, RgbaImage};

use crate::error::{Error, Result};
use crate::io::Reader;
use crate::tags::{code::*, Tag};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Jpeg,
    Png,
    Gif,
    Jxr,
}

impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Format::Jpeg => "jpg",
            Format::Png => "png",
            Format::Gif => "gif",
            Format::Jxr => "jxr",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Format::Jpeg => "image/jpeg",
            Format::Png => "image/png",
            Format::Gif => "image/gif",
            Format::Jxr => "image/vnd.ms-photo",
        }
    }
}

pub fn is_image(code: u16) -> bool {
    matches!(code, DEFINE_BITS | DEFINE_BITS_JPEG2 | DEFINE_BITS_JPEG3 | DEFINE_BITS_JPEG4 | DEFINE_BITS_LOSSLESS | DEFINE_BITS_LOSSLESS2 | IGGY_EXTERNAL_IMAGE)
}

fn has_error_header(d: &[u8]) -> bool {
    d.len() > 4 && d[..4] == [0xff, 0xd9, 0xff, 0xd8]
}

pub fn sniff(d: &[u8]) -> Option<Format> {
    if has_error_header(d) || (d.len() > 2 && d[0] == 0xff && d[1] == 0xd8) {
        Some(Format::Jpeg)
    } else if d.len() > 6 && &d[..4] == b"GIF8" && (d[4] == b'7' || d[4] == b'9') && d[5] == b'a' {
        Some(Format::Gif)
    } else if d.len() > 4 && d[..4] == [0x49, 0x49, 0xbc, 0x01] {
        Some(Format::Jxr)
    } else if d.len() > 8 && d[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a] {
        Some(Format::Png)
    } else {
        None
    }
}

fn marker_has_length(m: u8) -> bool {
    m != 0 && m != 0xd8 && m != 0xd9 && !(0xd0..=0xd7).contains(&m)
}

/// Drops the erroneous `FFD9 FFD8` prefix and the extra
/// EOI/SOI pairs Flash allows between table and image data.
pub fn fix_jpeg(d: &[u8]) -> Vec<u8> {
    if d.len() < 2 || d[0] != 0xff || (d[1] != 0xd8 && d[1] != 0xd9) {
        return d.to_vec();
    }
    let mut i = 2;
    if d[1] == 0xd9 {
        if d.len() < 6 || d[2] != 0xff || d[3] != 0xd8 || d[4] != 0xff || d[5] != 0xd8 {
            return d.to_vec();
        }
        i = 6;
    }
    let mut out = Vec::with_capacity(d.len());
    out.extend_from_slice(&[0xff, 0xd8]);
    let mut prev_eoi = false;
    while i < d.len() {
        let b = d[i];
        i += 1;
        if b != 0xff {
            out.push(b);
            prev_eoi = false;
            continue;
        }
        let Some(&m) = d.get(i) else {
            break;
        };
        i += 1;
        if m == 0 {
            out.extend_from_slice(&[0xff, 0]);
            prev_eoi = false;
            continue;
        }
        if m == 0xd8 {
            // Repeated SOI, or EOI+SOI: drop.
        } else if prev_eoi {
            out.extend_from_slice(&[0xff, 0xd9, 0xff, m]);
        } else if m != 0xd9 {
            out.extend_from_slice(&[0xff, m]);
        }
        if marker_has_length(m) {
            if i + 2 > d.len() {
                out.extend_from_slice(&d[i..]);
                return out;
            }
            let len = ((d[i] as usize) << 8) | d[i + 1] as usize;
            let end = (i + len.max(2)).min(d.len());
            out.extend_from_slice(&d[i..end]);
            i = end;
        }
        prev_eoi = m == 0xd9;
    }
    if prev_eoi {
        out.extend_from_slice(&[0xff, 0xd9]);
    }
    out
}

const MAX_LOSSLESS_PIXELS: usize = 67_108_864;

fn inflate_limited(d: &[u8], limit: usize) -> Result<Vec<u8>> {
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
            "invalid lossless image stream: expected {expected} bytes, got {} ({status:?})", out.len()
        )));
    }
    Ok(out)
}

/// A decoded bitmap: the original encoded bytes when they can be written as-is, and
/// the pixels when the image has to be (re)encoded.
pub struct Bitmap {
    pub id: u16,
    pub original: Option<(Format, Vec<u8>)>,
    alpha: Option<Vec<u8>>,
    lossless: Option<RgbaImage>,
}

/// How `IggyExternalImage` resolves its companion `.raw.iggytex` bytes.
#[derive(Clone, Copy)]
pub(crate) enum CompanionSource<'a> {
    /// Legacy fallback: look up in the process-global companion registry.
    Global,
    /// Per-SWF isolated lookup: `Some(bytes)` when bound on this side, `None` when missing
    /// (must never fall back to the global registry).
    Explicit(Option<&'a [u8]>),
}

impl Bitmap {
    pub fn read(tag: &Tag, jpeg_tables: Option<&[u8]>) -> Result<Bitmap> {
        Self::read_with_preview(tag, jpeg_tables, true, CompanionSource::Global)
    }

    #[allow(dead_code)]
    pub(crate) fn read_for_diff(tag: &Tag, jpeg_tables: Option<&[u8]>) -> Result<Bitmap> {
        Self::read_with_preview(tag, jpeg_tables, false, CompanionSource::Global)
    }

    pub(crate) fn read_for_diff_with_companion(
        tag: &Tag,
        jpeg_tables: Option<&[u8]>,
        companion: CompanionSource<'_>,
    ) -> Result<Bitmap> {
        Self::read_with_preview(tag, jpeg_tables, false, companion)
    }

    fn read_with_preview(
        tag: &Tag,
        jpeg_tables: Option<&[u8]>,
        preview: bool,
        companion: CompanionSource<'_>,
    ) -> Result<Bitmap> {
        if tag.code == IGGY_EXTERNAL_IMAGE {
            let e = crate::iggy::texture::External::read(&tag.body)?;
            let id = tag.character_id().unwrap_or(0);
            if !e.replacement.is_empty() {
                return Ok(Bitmap { id, original: Some(encoded(&e.replacement)), alpha: None, lossless: None });
            }
            let img = if preview {
                e.image()
            } else {
                match companion {
                    CompanionSource::Global => e.image_for_diff()?,
                    CompanionSource::Explicit(bytes) => e.image_for_diff_with(bytes)?,
                }
            };
            return Ok(Bitmap { id, original: None, alpha: None, lossless: Some(img) });
        }
        let mut r = Reader::new(&tag.body);
        let id = r.u16()?;
        match tag.code {
            DEFINE_BITS => {
                let mut data = jpeg_tables.unwrap_or(&[]).to_vec();
                data.extend_from_slice(r.rest());
                Ok(Bitmap { id, original: Some((Format::Jpeg, fix_jpeg(&data))), alpha: None, lossless: None })
            }
            DEFINE_BITS_JPEG2 => Ok(Bitmap { id, original: Some(encoded(r.rest())), alpha: None, lossless: None }),
            DEFINE_BITS_JPEG3 | DEFINE_BITS_JPEG4 => {
                let alpha_offset = r.u32()? as usize;
                if tag.code == DEFINE_BITS_JPEG4 {
                    r.u16()?;
                }
                let rest = r.rest();
                let strict = !preview;
                let split = if alpha_offset > rest.len() {
                    if strict {
                        return Err(Error::Other(format!(
                            "JPEG alpha offset {alpha_offset} exceeds image payload ({} bytes)",
                            rest.len()
                        )));
                    }
                    // Preview and export keep the legacy clamp to an opaque image.
                    rest.len()
                } else {
                    alpha_offset
                };
                let (img, alpha) = rest.split_at(split);
                let (fmt, bytes) = encoded(img);
                let alpha = if fmt == Format::Jpeg && !alpha.is_empty() {
                    let dimensions = image::ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Jpeg)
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
                            if strict {
                                let inflated = inflate_limited(alpha, expected)?;
                                if inflated.len() != expected {
                                    return Err(Error::Other(format!(
                                        "JPEG alpha bitmap truncated: expected {expected} bytes for {w}x{h}, got {}",
                                        inflated.len()
                                    )));
                                }
                                Some(inflated)
                            } else {
                                // Preview and export stay bounded by the pixel limit but tolerate
                                // partial, malformed or oversized alpha streams like the old decoder.
                                // Missing pixels keep the JPEG's own opaque alpha (255), matching the
                                // previous `zip` behavior.
                                let mut inflated = Vec::new();
                                let _ = flate2::read::ZlibDecoder::new(alpha)
                                    .take(expected as u64)
                                    .read_to_end(&mut inflated);
                                if inflated.is_empty() {
                                    None
                                } else {
                                    inflated.resize(expected, 255);
                                    Some(inflated)
                                }
                            }
                        }
                        Err(e) if strict => {
                            return Err(Error::Other(format!("invalid JPEG image data: {e}")));
                        }
                        Err(_) => {
                            // Preview/export defers JPEG decoding errors to pixel extraction;
                            // keep the alpha stream recognized but safely capped.
                            let mut inflated = Vec::new();
                            let _ = flate2::read::ZlibDecoder::new(alpha)
                                .take(MAX_LOSSLESS_PIXELS as u64)
                                .read_to_end(&mut inflated);
                            (!inflated.is_empty()).then_some(inflated)
                        }
                    }
                } else {
                    None
                };
                Ok(Bitmap { id, original: Some((fmt, bytes)), alpha, lossless: None })
            }
            DEFINE_BITS_LOSSLESS | DEFINE_BITS_LOSSLESS2 => {
                let img = lossless(&mut r, tag.code == DEFINE_BITS_LOSSLESS2, !preview)?;
                Ok(Bitmap { id, original: None, alpha: None, lossless: Some(img) })
            }
            _ => Err(Error::Other(format!("{} is not an image tag", tag.name()))),
        }
    }

    /// The format the default "PNG/GIF/JPEG" mode writes.
    pub fn native_format(&self) -> Format {
        match &self.original {
            Some((f, _)) if self.alpha.is_none() => *f,
            _ => Format::Png,
        }
    }

    /// Encoded bytes in the native format; `force_png` re-encodes everything as PNG.
    pub fn encode(&self, force_png: bool) -> Result<(Format, Vec<u8>)> {
        if !force_png || self.native_format() == Format::Png {
            if let (Some((f, b)), None) = (&self.original, &self.alpha) {
                return Ok((*f, b.clone()));
            }
        }
        let img = self.pixels()?;
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).map_err(|e| Error::Other(e.to_string()))?;
        Ok((Format::Png, out.into_inner()))
    }

    pub fn pixels(&self) -> Result<RgbaImage> {
        if let Some(img) = &self.lossless {
            return Ok(img.clone());
        }
        let (fmt, bytes) = self.original.as_ref().unwrap();
        if *fmt == Format::Jxr {
            return Err(Error::Other("JPEG XR images can only be exported as-is".into()));
        }
        let mut img = image::load_from_memory(bytes).map_err(|e| Error::Other(e.to_string()))?.to_rgba8();
        if let Some(alpha) = &self.alpha {
            // `zip` would silently ignore a short alpha stream and keep the JPEG's own alpha for
            // the remaining pixels, which can make a truncated bitmap compare equal.
            let expected = (img.width() as usize)
                .checked_mul(img.height() as usize)
                .ok_or_else(|| Error::Other("JPEG dimensions overflow".into()))?;
            if alpha.len() != expected {
                return Err(Error::Other(format!(
                    "JPEG alpha bitmap truncated: expected {expected} bytes for {}x{}, got {}",
                    img.width(),
                    img.height(),
                    alpha.len()
                )));
            }
            for (px, &a) in img.pixels_mut().zip(alpha.iter()) {
                // Colour channels of JPEG3 data are premultiplied by the separate alpha.
                for c in &mut px.0[..3] {
                    *c = unpremultiply(*c, a);
                }
                px.0[3] = a;
            }
        }
        Ok(img)
    }
}

fn unpremultiply(c: u8, a: u8) -> u8 {
    if a == 0 {
        if c == 0 { 0 } else { 255 }
    } else {
        ((c as u32 * 255) / a as u32).min(255) as u8
    }
}

fn encoded(d: &[u8]) -> (Format, Vec<u8>) {
    match sniff(d) {
        Some(Format::Jpeg) | None => (Format::Jpeg, fix_jpeg(d)),
        Some(f) => (f, d.to_vec()),
    }
}

fn lossless(r: &mut Reader, alpha: bool, strict: bool) -> Result<RgbaImage> {
    let format = r.u8()?;
    if !matches!(format, 3..=5) {
        return Err(Error::Other(format!("unknown lossless bitmap format {format}")));
    }
    let w = r.u16()? as usize;
    let h = r.u16()? as usize;
    let colors = if format == 3 { r.u8()? as usize + 1 } else { 0 };
    if w * h > MAX_LOSSLESS_PIXELS {
        return Err(Error::Other(format!("lossless bitmap exceeds {MAX_LOSSLESS_PIXELS} pixels: {w}x{h}")));
    }
    let entry = if alpha { 4 } else { 3 };
    let table = colors * entry;
    let stride = match format {
        3 => (w + 3) & !3,
        4 => (w * 2 + 3) & !3,
        _ => w * 4,
    };
    let data = if strict {
        inflate_exact(r.rest(), table + h * stride)?
    } else {
        // Preview tolerates partial rows and fills missing channels with zero.
        let mut data = Vec::new();
        let limit = (table + h * stride) as u64;
        let _ = flate2::read::ZlibDecoder::new(r.rest()).take(limit).read_to_end(&mut data);
        data
    };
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
                    img.put_pixel(x as u32, y as u32, image::Rgba([s(v >> 10), s(v >> 5), s(v), 255]));
                }
            }
        }
        5 => {
            for y in 0..h {
                for x in 0..w {
                    let o = (y * w + x) * 4;
                    let c = [px(o + 1), px(o + 2), px(o + 3), if alpha { px(o) } else { 255 }];
                    img.put_pixel(x as u32, y as u32, image::Rgba(straight(c, alpha)));
                }
            }
        }
        _ => unreachable!("lossless bitmap format validated above"),
    }
    Ok(img)
}

/// DefineBitsLossless2 stores premultiplied colour.
fn straight(c: [u8; 4], premultiplied: bool) -> [u8; 4] {
    if !premultiplied || c[3] == 255 {
        return c;
    }
    [unpremultiply(c[0], c[3]), unpremultiply(c[1], c[3]), unpremultiply(c[2], c[3]), c[3]]
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use image::{ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

    use super::{fix_jpeg, lossless, Bitmap, Format};
    use crate::iggy::texture::register_companion;
    use crate::io::{Reader, Writer};
    use crate::tags::code::{
        DEFINE_BITS_JPEG3, DEFINE_BITS_JPEG4, DEFINE_BITS_LOSSLESS, DEFINE_BITS_LOSSLESS2,
        IGGY_EXTERNAL_IMAGE,
    };
    use crate::Tag;

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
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

    #[test]
    fn lossless_enforces_the_pixel_limit_before_decompression() {
        for format in [3, 4, 5] {
            let body = lossless_body(format, 8193, 8192, 1, vec![0xff]);
            let error = lossless(&mut Reader::new(&body), false, false).unwrap_err().to_string();
            assert!(error.contains("67108864"), "format {format}: {error}");
        }
        for code in [DEFINE_BITS_LOSSLESS, DEFINE_BITS_LOSSLESS2] {
            let mut body = vec![1, 0];
            body.extend_from_slice(&lossless_body(5, 8193, 8192, 1, vec![0xff]));
            let error = error_text(Bitmap::read_for_diff(&Tag::new(code, body), None));
            assert!(error.contains("67108864"), "{error}");
        }
        let body = lossless_body(5, 1, 1, 1, zlib(&[0; 4]));
        assert_eq!(lossless(&mut Reader::new(&body), false, false).unwrap().dimensions(), (1, 1));
    }

    #[test]
    fn external_read_for_diff_propagates_companion_errors() {
        let tag = external_tag(8, "lumen-export-test-missing.raw.iggytex", Vec::new());
        let error = error_text(Bitmap::read_for_diff(&tag, None));
        assert!(error.contains("companion .raw.iggytex is missing"), "{error}");

        register_companion("lumen-export-test-corrupt.raw.iggytex", vec![1, 2]);
        let tag = external_tag(8, "lumen-export-test-corrupt.raw.iggytex", Vec::new());
        let error = error_text(Bitmap::read_for_diff(&tag, None));
        assert!(error.contains("cannot decode companion .raw.iggytex"), "{error}");
    }

    #[test]
    fn external_replacement_works_without_a_companion_in_both_modes() {
        let mut png = Cursor::new(Vec::new());
        RgbaImage::from_pixel(1, 1, Rgba([40, 50, 60, 255])).write_to(&mut png, ImageFormat::Png).unwrap();
        let tag = external_tag(8, "replacement-missing.raw.iggytex", png.into_inner());
        for read in [Bitmap::read, Bitmap::read_for_diff] {
            let bitmap = read(&tag, None).unwrap();
            assert_eq!(bitmap.id, 8);
            assert_eq!(bitmap.pixels().unwrap().get_pixel(0, 0).0, [40, 50, 60, 255]);
        }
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
    fn lossless_rejects_unknown_format_before_decompression_or_allocation() {
        let bomb = zlib(&vec![0u8; 256 * 1024]);
        for format in [0, 2, 6, 99] {
            let body = lossless_body(format, 8192, 8192, 1, bomb.clone());
            let error = lossless(&mut Reader::new(&body), false, false).unwrap_err().to_string();
            assert!(
                error.contains(&format!("unknown lossless bitmap format {format}")),
                "format {format}: {error}"
            );
        }
        for code in [DEFINE_BITS_LOSSLESS, DEFINE_BITS_LOSSLESS2] {
            let mut body = vec![1, 0];
            body.extend_from_slice(&lossless_body(99, 8192, 8192, 1, bomb.clone()));
            let error = error_text(Bitmap::read_for_diff(&Tag::new(code, body), None));
            assert!(error.contains("unknown lossless bitmap format 99"), "{error}");
        }
    }

    #[test]
    fn lossless_diff_requires_padded_rows_and_a_complete_stream() {
        // Three pixels per row, two rows, two palette entries for format 3.
        for (format, alpha, size) in [(3, false, 14), (3, true, 16), (4, false, 16), (5, true, 24)] {
            let tag = |payload| {
                let mut body = vec![1, 0];
                body.extend(lossless_body(format, 3, 2, 2, payload));
                Tag::new(if alpha { DEFINE_BITS_LOSSLESS2 } else { DEFINE_BITS_LOSSLESS }, body)
            };
            let pixels = vec![0; size];
            let complete = zlib(&pixels);
            Bitmap::read_for_diff(&tag(complete.clone()), None).unwrap();
            let short = tag(zlib(&pixels[..size - 1]));
            assert!(Bitmap::read(&short, None).is_ok());
            assert!(Bitmap::read_for_diff(&short, None).is_err());
            let cut = tag(complete[..complete.len() - 2].to_vec());
            assert!(Bitmap::read_for_diff(&cut, None).is_err());
            let mut corrupt = complete;
            *corrupt.last_mut().unwrap() ^= 1;
            assert!(Bitmap::read_for_diff(&tag(corrupt), None).is_err());
        }
    }

    #[test]
    fn jpeg3_and_jpeg4_bound_and_validate_alpha_streams() {
        let jpeg = jpeg_bytes(2, 2, [100, 120, 140]);
        let valid_alpha = zlib(&[255, 128, 64, 0]);
        let over_by_one = zlib(&[255; 5]);
        let alpha_bomb = zlib(&vec![0u8; 1024 * 1024]);
        let malformed_alpha = [0xff, 0x00, 0x01, 0x02];
        let mut oversized_jpeg = jpeg.clone();
        let sof0 = oversized_jpeg
            .windows(2)
            .position(|w| w == [0xff, 0xc0])
            .expect("encoded JPEG should have an SOF0 marker");
        oversized_jpeg[sof0 + 5..sof0 + 7].copy_from_slice(&10_000u16.to_be_bytes());
        oversized_jpeg[sof0 + 7..sof0 + 9].copy_from_slice(&10_000u16.to_be_bytes());
        let corrupt_jpeg = [0xff, 0xd8, 0xff, 0xd9];

        for code in [DEFINE_BITS_JPEG3, DEFINE_BITS_JPEG4] {
            let ok_tag = jpeg_alpha_tag(code, 3, &jpeg, &valid_alpha);
            let bitmap = Bitmap::read_for_diff(&ok_tag, None).unwrap();
            assert_eq!(bitmap.native_format(), Format::Png);
            let pixels = bitmap.pixels().unwrap();
            assert_eq!(pixels.dimensions(), (2, 2));
            assert_eq!(
                pixels.pixels().map(|p| p.0[3]).collect::<Vec<_>>(),
                vec![255, 128, 64, 0]
            );

            let bad_tag = jpeg_alpha_tag(code, 3, &jpeg, &malformed_alpha);
            let error = error_text(Bitmap::read_for_diff(&bad_tag, None));
            assert!(error.contains("invalid zlib image data"), "{error}");

            for over in [&over_by_one, &alpha_bomb] {
                let over_tag = jpeg_alpha_tag(code, 3, &jpeg, over);
                let error = error_text(Bitmap::read_for_diff(&over_tag, None));
                assert!(error.contains("exceeds 4 bytes"), "{error}");
            }

            // A short stream used to leave the missing pixels with the JPEG's own alpha.
            for short in [zlib(&[]), zlib(&[255, 128])] {
                let short_tag = jpeg_alpha_tag(code, 3, &jpeg, &short);
                let error = error_text(Bitmap::read_for_diff(&short_tag, None));
                assert!(error.contains("truncated"), "{error}");
            }

            let huge_tag = jpeg_alpha_tag(code, 3, &oversized_jpeg, &valid_alpha);
            let error = error_text(Bitmap::read_for_diff(&huge_tag, None));
            assert!(error.contains("67108864"), "{error}");

            let corrupt_tag = jpeg_alpha_tag(code, 3, &corrupt_jpeg, &valid_alpha);
            let error = error_text(Bitmap::read_for_diff(&corrupt_tag, None));
            assert!(error.contains("invalid JPEG image data"), "{error}");

            // Out-of-bounds alpha_offset must error explicitly instead of clamping to an
            // empty alpha stream and silently treating the image as opaque.
            let mut oob_body = Vec::new();
            oob_body.extend_from_slice(&3u16.to_le_bytes());
            oob_body.extend_from_slice(&((jpeg.len() as u32) + 1).to_le_bytes());
            if code == DEFINE_BITS_JPEG4 {
                oob_body.extend_from_slice(&0u16.to_le_bytes());
            }
            oob_body.extend_from_slice(&jpeg);
            let oob_tag = Tag::new(code, oob_body);
            let error = error_text(Bitmap::read_for_diff(&oob_tag, None));
            assert!(error.contains("JPEG alpha offset"), "{error}");
        }
    }

    #[test]
    fn jpeg3_and_jpeg4_preview_keeps_bounded_legacy_tolerance() {
        let jpeg = jpeg_bytes(2, 2, [100, 120, 140]);
        let valid_alpha = zlib(&[255, 128, 64, 0]);
        let over_by_one = zlib(&[255; 5]);
        let alpha_bomb = zlib(&vec![0u8; 1024 * 1024]);
        let malformed_alpha = [0xff, 0x00, 0x01, 0x02];
        let corrupt_jpeg = [0xff, 0xd8, 0xff, 0xd9];
        let mut oversized_jpeg = jpeg.clone();
        let sof0 = oversized_jpeg
            .windows(2)
            .position(|w| w == [0xff, 0xc0])
            .expect("encoded JPEG should have an SOF0 marker");
        oversized_jpeg[sof0 + 5..sof0 + 7].copy_from_slice(&10_000u16.to_be_bytes());
        oversized_jpeg[sof0 + 7..sof0 + 9].copy_from_slice(&10_000u16.to_be_bytes());
        let alpha_of = |code: u16, read: fn(&Tag, Option<&[u8]>) -> crate::Result<Bitmap>, body: Vec<u8>| {
            let bitmap = read(&Tag::new(code, body), None).unwrap();
            bitmap.pixels().unwrap().pixels().map(|p| p.0[3]).collect::<Vec<_>>()
        };

        for code in [DEFINE_BITS_JPEG3, DEFINE_BITS_JPEG4] {
            let valid_tag = jpeg_alpha_tag(code, 3, &jpeg, &valid_alpha);
            let bitmap = Bitmap::read(&valid_tag, None).unwrap();
            assert_eq!(bitmap.native_format(), Format::Png);
            assert_eq!(
                bitmap.pixels().unwrap().pixels().map(|p| p.0[3]).collect::<Vec<_>>(),
                vec![255, 128, 64, 0]
            );

            // Malformed alpha: bounded decode yields no alpha, image stays opaque.
            let bad_tag = jpeg_alpha_tag(code, 3, &jpeg, &malformed_alpha);
            let bitmap = Bitmap::read(&bad_tag, None).unwrap();
            assert_eq!(bitmap.native_format(), Format::Jpeg);
            assert_eq!(alpha_of(code, Bitmap::read, bad_tag.body), vec![255; 4]);

            // Extra decompressed bytes are capped at the pixel count, never expanded.
            for (over, expected_alpha) in [(&over_by_one, [255; 4]), (&alpha_bomb, [0; 4])] {
                let body = jpeg_alpha_tag(code, 3, &jpeg, over).body;
                assert_eq!(alpha_of(code, Bitmap::read, body), expected_alpha);
            }

            // Short streams fill missing pixels with the JPEG's own opaque alpha, as the
            // previous `zip` code did.
            let empty = jpeg_alpha_tag(code, 3, &jpeg, &zlib(&[])).body;
            assert_eq!(alpha_of(code, Bitmap::read, empty), vec![255; 4]);
            let partial = jpeg_alpha_tag(code, 3, &jpeg, &zlib(&[255, 128])).body;
            assert_eq!(alpha_of(code, Bitmap::read, partial), vec![255, 128, 255, 255]);

            // A corrupt JPEG still parses as a bitmap; its decode error surfaces in pixels().
            let corrupt_body = jpeg_alpha_tag(code, 3, &corrupt_jpeg, &valid_alpha).body;
            let bitmap = Bitmap::read(&Tag::new(code, corrupt_body), None).unwrap();
            assert!(bitmap.pixels().is_err());

            // The pixel cap remains a hard security bound for preview as well.
            let huge_tag = jpeg_alpha_tag(code, 3, &oversized_jpeg, &valid_alpha);
            let error = error_text(Bitmap::read(&huge_tag, None));
            assert!(error.contains("67108864"), "{error}");

            // An out-of-bounds offset clamps to an opaque image in preview only.
            let mut oob_body = Vec::new();
            oob_body.extend_from_slice(&3u16.to_le_bytes());
            oob_body.extend_from_slice(&((jpeg.len() as u32) + 1).to_le_bytes());
            if code == DEFINE_BITS_JPEG4 {
                oob_body.extend_from_slice(&0u16.to_le_bytes());
            }
            oob_body.extend_from_slice(&jpeg);
            let bitmap = Bitmap::read(&Tag::new(code, oob_body.clone()), None).unwrap();
            assert_eq!(bitmap.native_format(), Format::Jpeg);
            assert_eq!(alpha_of(code, Bitmap::read, oob_body), vec![255; 4]);
        }
    }

    #[test]
    fn fixes_error_header_and_inner_eoi_soi() {
        let tables = [0xff, 0xd8, 0xff, 0xdb, 0x00, 0x03, 0x01, 0xff, 0xd9];
        let image = [0xff, 0xd8, 0xff, 0xc0, 0x00, 0x02, 0x55, 0xff, 0xd9];
        let mut joined = vec![0xff, 0xd9, 0xff, 0xd8];
        joined.extend_from_slice(&tables);
        joined.extend_from_slice(&image);
        let fixed = fix_jpeg(&joined);
        assert_eq!(fixed, [0xff, 0xd8, 0xff, 0xdb, 0x00, 0x03, 0x01, 0xff, 0xc0, 0x00, 0x02, 0x55, 0xff, 0xd9]);
    }
}
