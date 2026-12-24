//! Files holding several SWFs: ZIP archives, SWC libraries (the SWFs
//! their catalog lists) and any other file, searched for embedded SWF headers.

use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path};

use crate::container;
use crate::error::{Error, Result};
use crate::swf::Swf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Zip,
    Swc,
    /// SWFs found inside another file, keyed by their offset as `[offset]`.
    Binary,
    /// An Iggy movie, converted to SWF and back.
    Iggy,
}

pub struct Bundle {
    pub kind: Kind,
    /// Openable files in archive order, by key.
    pub entries: Vec<(String, Vec<u8>)>,
    /// Sidecar `.raw.iggytex` companions bound per entry key. An Iggy entry always has an
    /// entry here, even when its sidecar is missing (`isolated`), so parsing it never falls
    /// back to the process-global companion registry.
    iggy_companions: BTreeMap<String, EntryCompanions>,
}

#[derive(Default)]
struct EntryCompanions {
    files: BTreeMap<String, Vec<u8>>,
    isolated: bool,
}

impl Bundle {
    fn plain(kind: Kind, entries: Vec<(String, Vec<u8>)>) -> Bundle {
        Bundle { kind, entries, iggy_companions: BTreeMap::new() }
    }

    /// Only archives can take an edited SWF back.
    pub fn read_only(&self) -> bool {
        self.kind == Kind::Binary
    }

    /// The companion `.raw.iggytex` bytes bound to `key`, if its sidecar was found.
    pub fn companion(&self, key: &str, file_name: &str) -> Option<&[u8]> {
        self.iggy_companions
            .get(key)?
            .files
            .get(&file_name.to_ascii_lowercase())
            .map(Vec::as_slice)
    }

    /// Whether `key` is an Iggy entry whose companions were resolved locally (even when the
    /// sidecar was missing), so it must not fall back to the process-global registry.
    pub fn has_iggy_companions(&self, key: &str) -> bool {
        self.iggy_companions
            .get(key)
            .is_some_and(|companions| companions.isolated || !companions.files.is_empty())
    }

    /// Parses entry `key`, attaching the companion bound to that entry. For an Iggy entry whose
    /// sidecar was missing, the returned SWF is isolated from the global companion registry.
    pub fn swf(&self, key: &str) -> Result<Swf> {
        let (_, bytes) = self
            .entries
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .ok_or_else(|| Error::Other(format!("the bundle has no entry {key}")))?;
        let mut swf = Swf::parse(bytes)?;
        if let Some(companions) = self.iggy_companions.get(key) {
            if companions.isolated {
                swf.isolate_iggy_companions();
            }
            for (file_name, data) in &companions.files {
                swf.attach_iggy_companion(file_name, data.clone());
            }
        }
        Ok(swf)
    }
}

/// A companion filename is only accepted as a single normal component, never a path.
pub(crate) fn is_plain_file_name(name: &str) -> bool {
    if name.is_empty() || name.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

fn read_sidecar(path: &Path, file_name: &str) -> Option<Vec<u8>> {
    if !is_plain_file_name(file_name) {
        return None;
    }
    std::fs::read(path.with_file_name(file_name)).ok()
}

fn bind_iggy_sidecar(swf: &mut Swf, file_name: &str, data: Option<Vec<u8>>) {
    swf.isolate_iggy_companions();
    if let Some(data) = data {
        swf.attach_iggy_companion(file_name, data);
    }
}

/// Opens one SWF from `data`: an Iggy movie resolves and binds its sidecar `.raw.iggytex`
/// locally instead of registering it in the process-global companion table; a missing sidecar
/// isolates the SWF from that table.
pub fn open_swf(path: &Path, data: &[u8]) -> Result<Swf> {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
    if ext.as_deref() != Some("iggy") {
        return Swf::parse(data);
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let file = crate::iggy::file::IggyFile::read(data, name.as_deref())?;
    let mut swf = crate::iggy::to_swf::to_swf(&file)?;
    let companion = read_sidecar(path, &file.swf.texture_resource_name);
    bind_iggy_sidecar(&mut swf, &file.swf.texture_resource_name, companion);
    Ok(swf)
}

/// `OpenableSourceInfo.isBundle`: anything not named like a SWF or ABC file.
pub fn is_bundle(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
    !matches!(ext.as_deref(), Some("swf" | "spl" | "swt" | "gfx" | "abc"))
}

pub fn open(path: &Path, data: &[u8]) -> Result<Bundle> {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
    match ext.as_deref() {
        Some("swc") => Ok(Bundle::plain(Kind::Swc, swc_entries(data)?)),
        Some("zip") => Ok(Bundle::plain(Kind::Zip, zip_entries(data, openable)?)),
        Some("iggy") => {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
            let file = crate::iggy::file::IggyFile::read(data, name.as_deref())?;
            let key = file.swf.name.clone();
            let companion_name = file.swf.texture_resource_name.clone();
            let entries = vec![(key.clone(), crate::iggy::to_swf::swf_bytes(&file)?)];
            let mut companions = EntryCompanions { isolated: true, ..Default::default() };
            if let Some(data) = read_sidecar(path, &companion_name) {
                companions.files.insert(companion_name.to_ascii_lowercase(), data);
            }
            Ok(Bundle {
                kind: Kind::Iggy,
                entries,
                iggy_companions: BTreeMap::from([(key, companions)]),
            })
        }
        _ => Ok(Bundle::plain(Kind::Binary, search(data))),
    }
}

fn openable(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [".swf", ".spl", ".gfx", ".abc"].iter().any(|e| n.ends_with(e))
}

fn zip_err(e: zip::result::ZipError) -> Error {
    Error::Other(format!("ZIP: {e}"))
}

fn zip_entries(data: &[u8], keep: impl Fn(&str) -> bool) -> Result<Vec<(String, Vec<u8>)>> {
    let mut z = zip::ZipArchive::new(Cursor::new(data)).map_err(zip_err)?;
    let mut out = Vec::new();
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(zip_err)?;
        let name = f.name().map_err(zip_err)?.into_owned();
        if f.is_file() && keep(&name) {
            let mut v = Vec::new();
            f.read_to_end(&mut v)?;
            out.push((name, v));
        }
    }
    Ok(out)
}

/// `SWC.initBundle`: the `path` of every `library` in catalog.xml.
fn swc_entries(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let catalog = zip_entries(data, |n| n == "catalog.xml")?;
    let mut paths = Vec::new();
    if let Some((_, xml)) = catalog.first() {
        if let Ok(doc) = roxmltree::Document::parse(&String::from_utf8_lossy(xml)) {
            for n in doc.descendants().filter(|n| n.tag_name().name().eq_ignore_ascii_case("library")) {
                if let Some(p) = n.attribute("path") {
                    paths.push(p.to_string());
                }
            }
        }
    }
    zip_entries(data, |n| paths.iter().any(|p| p == n))
}

/// `putOpenable`: the file at `path` (bytes `data`) with entry `key` replaced by `swf`; an
/// Iggy file takes the SWF's changes like `IggySwfBundle`.
pub fn put(path: &Path, data: &[u8], key: &str, swf: &[u8]) -> Result<Vec<u8>> {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("iggy")) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let mut file = crate::iggy::file::IggyFile::read(data, name.as_deref())?;
        crate::iggy::from_swf::update(&mut file, &Swf::parse(swf)?)?;
        return file.save();
    }
    replace(data, key, swf)
}

/// `ZippedBundle.putOpenable`: the archive with entry `key` replaced by `swf`.
pub fn replace(archive: &[u8], key: &str, swf: &[u8]) -> Result<Vec<u8>> {
    let mut z = zip::ZipArchive::new(Cursor::new(archive)).map_err(zip_err)?;
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let mut found = false;
    for i in 0..z.len() {
        let f = z.by_index_raw(i).map_err(zip_err)?;
        let name = f.name().map_err(zip_err)?.into_owned();
        if name == key {
            found = true;
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            drop(f);
            w.start_file(name, opts).map_err(zip_err)?;
            w.write_all(swf)?;
        } else {
            w.raw_copy_file(f).map_err(zip_err)?;
        }
    }
    if !found {
        return Err(Error::Other(format!("the archive has no entry {key}")));
    }
    Ok(w.finish().map_err(zip_err)?.into_inner())
}

/// `SwfHeaderStreamSearch` and `SWFSearch` in ALL mode: every offset where a SWF header
/// starts a file that parses with tags, keyed `[offset]`.
pub fn search(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for i in 0..data.len().saturating_sub(4) {
        let m = match &data[i..i + 3] {
            [b'F' | b'C' | b'Z', b'W', b'S'] | [b'G' | b'C', b'F', b'X'] => true,
            _ => false,
        };
        if !m {
            continue;
        }
        let Some(len) = container::encoded_len(&data[i..]) else { continue };
        let slice = &data[i..i + len];
        let Ok(swf) = Swf::parse(slice) else { continue };
        let ok = swf.header.file_size > 0
            && swf.header.version > 0
            && swf.header.version <= 64
            && !swf.timeline.tags.is_empty()
            && !swf.warnings.iter().any(|w| w.contains("ended early") || w.contains("decompressed") || w.contains("shorter"));
        if ok {
            out.push((format!("[{i}]"), slice.to_vec()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{open, open_swf, Kind};
    use crate::diff::{diff_swfs, AssetChange, DiffOptions};
    use crate::export::Kind as AssetKind;
    use crate::tags::code;
    use crate::types::Rect;
    use crate::{Compression, SaveOptions, Swf, Tag};

    fn external_body(file_name: &str) -> Vec<u8> {
        let mut body = vec![1, 2, 0, 1, 0, 1, 0];
        body.resize(30, 0);
        body.extend_from_slice(file_name.as_bytes());
        body.extend_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0]);
        body
    }

    fn movie(tags: Vec<Tag>) -> Swf {
        let mut tags = tags;
        tags.push(Tag::new(code::END, vec![]));
        let bytes = Swf::new(
            10,
            Rect { x_min: 0, x_max: 800, y_min: 0, y_max: 600 },
            24.0,
            1,
            tags,
        )
        .save(&SaveOptions { compression: Compression::None, encrypt: false })
        .unwrap();
        Swf::parse(&bytes).unwrap()
    }

    #[test]
    fn iggy_entries_bind_their_own_sidecar_and_isolate_missing_ones() {
        let pid = std::process::id();
        let movie_name = format!("bundle-{pid}.swf");
        let companion_name = format!("bundle-{pid}.raw.iggytex");
        let movie_swf = movie(vec![Tag::new(code::IGGY_EXTERNAL_IMAGE, external_body(&companion_name))]);
        let (mut iggy, warnings) =
            crate::iggy::from_swf::create(&movie_swf, crate::iggy::file::Variant::X64, &movie_name).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let iggy = iggy.save().unwrap();

        let root = std::env::temp_dir().join(format!("lumen-bundle-iggy-{pid}"));
        let _ = std::fs::remove_dir_all(&root);
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        let missing_dir = root.join("missing");
        for d in [&old_dir, &new_dir, &missing_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let iggy_name = format!("bundle-{pid}.iggy");
        let old_tex = [10, 20, 30, 255];
        let new_tex = [90, 80, 70, 255];
        std::fs::write(old_dir.join(&iggy_name), &iggy).unwrap();
        std::fs::write(new_dir.join(&iggy_name), &iggy).unwrap();
        std::fs::write(missing_dir.join(&iggy_name), &iggy).unwrap();
        std::fs::write(old_dir.join(&companion_name), old_tex).unwrap();
        std::fs::write(new_dir.join(&companion_name), new_tex).unwrap();

        let old_path = old_dir.join(&iggy_name);
        let new_path = new_dir.join(&iggy_name);
        let missing_path = missing_dir.join(&iggy_name);

        let old_bundle = open(&old_path, &iggy).unwrap();
        assert_eq!(old_bundle.kind, Kind::Iggy);
        let key = old_bundle.entries[0].0.clone();
        assert_eq!(key, movie_name);
        assert_eq!(old_bundle.companion(&key, &companion_name), Some(&old_tex[..]));
        assert!(old_bundle.has_iggy_companions(&key));
        assert!(crate::iggy::texture::lookup_companion(&companion_name).is_none(), "bundle::open must not register globally");
        let old = old_bundle.swf(&key).unwrap();
        assert_eq!(old.iggy_companion(&companion_name), Some(&old_tex[..]));

        let new_bundle = open(&new_path, &iggy).unwrap();
        let new = new_bundle.swf(&key).unwrap();
        assert_eq!(new.iggy_companion(&companion_name), Some(&new_tex[..]));

        let via_open = open_swf(&old_path, &iggy).unwrap();
        assert_eq!(via_open.iggy_companion(&companion_name), Some(&old_tex[..]));

        let report = diff_swfs(&old, &new, &DiffOptions::default()).unwrap();
        let image_asset = report.assets.iter().find(|a| a.kind == AssetKind::Images).unwrap();
        let AssetChange::Modified { image: Some(image), .. } = &image_asset.change else {
            panic!("decoded image comparison: {report:#?}");
        };
        assert!(!image.pixel_equal);
        assert_eq!(image.changed_pixels, Some(1));

        // A globally registered texture must not satisfy a missing sidecar, nor leak into the
        // old side when comparing against that missing entry.
        crate::iggy::texture::register_companion(&companion_name, old_tex.to_vec());
        let missing_bundle = open(&missing_path, &iggy).unwrap();
        assert!(missing_bundle.has_iggy_companions(&key));
        assert!(missing_bundle.companion(&key, &companion_name).is_none());
        let missing = missing_bundle.swf(&key).unwrap();
        assert!(missing.has_iggy_companions());
        assert!(missing.iggy_companion(&companion_name).is_none());
        let check_pixels = |swf: &Swf, expected: [u8; 4]| {
            use crate::render::display::{base64, Renderer};
            use crate::render::svg::Bitmaps;

            let at = swf.timeline.tags.iter().position(|t| t.code == code::IGGY_EXTERNAL_IMAGE).unwrap();
            let id = swf.timeline.tags[at].character_id().unwrap();
            let exporter = crate::export::Exporter::new(swf);
            let preview = exporter.preview(&[at], 0).unwrap().unwrap();
            let files = exporter.export(&[at], Default::default()).unwrap();
            assert_eq!(files.len(), 1);
            for data in [&preview.data, &files[0].data] {
                let pixels = image::load_from_memory(data).unwrap().to_rgba8();
                assert_eq!(pixels.get_pixel(0, 0).0, expected);
            }
            let (uri, _, _) = Renderer::new(swf).bitmap(id).unwrap();
            assert_eq!(uri, format!("data:image/png;base64,{}", base64(&preview.data)));
        };
        check_pixels(&via_open, old_tex);
        check_pixels(&new, new_tex);
        check_pixels(&missing, [255, 0, 0, 255]);
        check_pixels(&movie_swf, old_tex);

        let missing_report = diff_swfs(&old, &missing, &DiffOptions::default()).unwrap();
        assert!(missing_report.warnings.iter().any(|w| w.contains("iggytex")), "{missing_report:#?}");
        let image_asset = missing_report.assets.iter().find(|a| a.kind == AssetKind::Images).unwrap();
        assert!(
            matches!(&image_asset.change, AssetChange::Modified { image: None, .. }),
            "{missing_report:#?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bundle_swf_reports_unknown_entry() {
        let path = PathBuf::from("game.exe");
        let bundle = open(&path, b"MZ junk").unwrap();
        let error = match bundle.swf("missing.swf") {
            Err(error) => error.to_string(),
            Ok(_) => panic!("expected an unknown bundle entry to fail"),
        };
        assert!(error.contains("no entry missing.swf"), "{error}");
    }
}
