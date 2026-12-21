use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use lumen::diff::{self, unique_visual_stem, DiffKind, DiffOptions, ScriptMode};
use lumen::export::{Exporter, Kind, Options};
use lumen::tree::{self, Node};
use lumen::{Compression, SaveOptions, Swf};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "lumen-swf-cli", version = option_env!("LUMEN_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")), about = "Lumen-SWF command line")]
struct Cli {
    /// Remove obfuscation traps from scripts before decompiling
    #[arg(long, global = true)]
    deobfuscate: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Compile an AS3 or MXML application into a SWF, taking mxmlc's own arguments
    #[command(after_help = "Takes the arguments mxmlc.jar takes, for example:
  lumen-swf-cli mxmlc -load-config= -external-library-path=playerglobal.swc -target-player=11.2 -swf-version=15 -default-size 601 502 -default-frame-rate 24 -default-background-color=0 -source-path src lib -output out.swf src/Main.as
With a Flex SDK (FLEX_HOME, or +flexlib=<sdk>/frameworks) the SDK's flex-config.xml applies first, as with mxmlc:
  lumen-swf-cli mxmlc -static-link-runtime-shared-libraries=true src/App.mxml")]
    Mxmlc {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compare two SWFs, inspecting their headers, assets, and scripts
    #[command(after_help = format!("Examples:
  lumen-swf-cli diff old.swf new.swf
  lumen-swf-cli diff old.swf new.swf --kinds scripts --mode pcode
  lumen-swf-cli diff old.swf new.swf --format git --out report.diff
  lumen-swf-cli diff old.swf new.swf --format stat --summary-limit 10
  lumen-swf-cli diff old.swf new.swf --format json --out report.json
  lumen-swf-cli diff old.swf new.swf --filter 'com.example.*'
  lumen-swf-cli diff old.swf new.swf --filter 'com.example.ui.?elp'

--format json is complete; stat prints summary counts and the capped semantic overview, with
no line hunks. bindings covers the SWF's document-class and symbol/export bindings
(DocumentClass, SymbolClass, ExportAssets tags).

--filter matches a fully qualified script name or an asset key. A plain pattern is a prefix
match; * matches any run of characters and ? matches one character. The filter applies to
reported scripts/assets and never hides incomplete diagnostics. For example:
  --filter com.example          selects com.example.Main and com.example.ui.Panel
  --filter 'com.example.*'      selects com.example.Main (glob)
  --filter 'com.example.ui.?elp' matches Help (one ?), not Help2

--kinds takes: {} (default all)", lumen::diff::DiffKind::canonical_names().join(", ")))]
    Diff(DiffArgs),
    /// Print the header and any parse warnings
    #[command(after_help = "Examples:
  lumen-swf-cli info movie.swf")]
    Info { file: PathBuf },
    /// Print the resource tree, or the raw tag list with --raw
    #[command(after_help = "Examples:
  lumen-swf-cli tags movie.swf
  lumen-swf-cli tags movie.swf --raw")]
    Tags {
        file: PathBuf,
        #[arg(long)]
        raw: bool,
    },
    /// Print the fields of one tag, addressed by path such as 12 or 12/3
    #[command(after_help = "Examples:
  lumen-swf-cli tag movie.swf 12
  lumen-swf-cli tag movie.swf 12/3")]
    Tag { file: PathBuf, path: String },
    /// Write the raw body of one tag to a file
    #[command(after_help = "Examples:
  lumen-swf-cli extract-tag movie.swf 12 body.bin")]
    ExtractTag { file: PathBuf, path: String, out: PathBuf },
    /// Export assets into <outdir>/<kind> folders
    #[command(after_help = "Examples:
  lumen-swf-cli export movie.swf outdir
  lumen-swf-cli export movie.swf outdir --kinds shapes,sprites --png
  lumen-swf-cli export movie.swf outdir --kinds scripts --pcode
  lumen-swf-cli export movie.swf outdir --select-class com.example.Main,com.example.ui.+
  lumen-swf-cli export movie.swf outdir --kinds frames --frames-svg --zoom 2")]
    Export {
        file: PathBuf,
        outdir: PathBuf,
        /// Comma-separated kinds: images, sounds, binaryData, fonts, texts, movies, shapes,
        /// morphshapes, frames, sprites, buttons, scripts (default all)
        #[arg(long, value_delimiter = ',')]
        kinds: Vec<String>,
        /// Write every image as PNG
        #[arg(long)]
        png: bool,
        /// Decode every sound to WAV
        #[arg(long)]
        wav: bool,
        /// Shapes and morph shapes as PNG instead of SVG
        #[arg(long)]
        shapes_png: bool,
        /// Frames, sprites and buttons as SVG instead of PNG
        #[arg(long)]
        frames_svg: bool,
        /// Texts as SVG instead of plain text
        #[arg(long)]
        texts_svg: bool,
        /// Raster scale for PNG output
        #[arg(long, default_value_t = 1.0)]
        zoom: f32,
        /// Scripts as p-code instead of decompiled ActionScript
        #[arg(long)]
        pcode: bool,
        /// Export only these AS3 classes, comma-separated: a full name, pkg.+ for a package,
        /// pkg.++ for a package and its subpackages. Exports scripts only unless --kinds is given
        #[arg(long, value_delimiter = ',')]
        select_class: Vec<String>,
    },
    /// Export the scripts of every SWF listed in a manifest with one pool of large-stack workers
    #[command(after_help = "Examples:
  lumen-swf-cli export-batch manifest.txt outroot
  lumen-swf-cli export-batch manifest.txt outroot --threads 16")]
    ExportBatch {
        /// UTF-8 manifest with one `input[\toutput-key]` per line; inputs are relative to the
        /// manifest's directory
        manifest: PathBuf,
        /// Root directory the output keys are created under
        output_root: PathBuf,
        /// Worker threads of the batch pool
        #[arg(long, default_value_t = 8)]
        threads: usize,
    },
    /// Render a character (by id) or a root frame (frame:N, 1-based) to .svg or .png
    #[command(after_help = "Examples:
  lumen-swf-cli render movie.swf 12 shape.svg
  lumen-swf-cli render movie.swf frame:5 frame.png --zoom 2")]
    Render {
        file: PathBuf,
        what: String,
        out: PathBuf,
        #[arg(long, default_value_t = 1.0)]
        zoom: f32,
    },
    /// Print the display list of a root frame (1-based)
    #[command(after_help = "Examples:
  lumen-swf-cli frame movie.swf 5")]
    Frame { file: PathBuf, frame: usize },
    /// List AS3 scripts (classes and package-level definitions) and AS1/2 scripts (export paths)
    #[command(after_help = "Examples:
  lumen-swf-cli scripts movie.swf")]
    Scripts { file: PathBuf },
    /// Print the p-code of a script: an AS3 full name such as com.example.Main, or an AS1/2
    /// export path such as frame_1/DoAction
    #[command(after_help = "Examples:
  lumen-swf-cli pcode movie.swf com.example.Main
  lumen-swf-cli pcode movie.swf com.example.Main --method \"instance initializer\"
  lumen-swf-cli pcode movie.swf frame_1/DoAction")]
    Pcode {
        file: PathBuf,
        name: String,
        /// One AS3 method, such as "instance initializer", "foo" or "static get bar"
        #[arg(long)]
        method: Option<String>,
    },
    /// Print the decompiled ActionScript of an AS3 script by full name
    #[command(after_help = "Examples:
  lumen-swf-cli as3 movie.swf com.example.Main
  lumen-swf-cli as3 movie.swf com.example.Main --deobfuscate")]
    As3 { file: PathBuf, name: String },
    /// Print the decompiled ActionScript of an AS1/2 script by export path, e.g. frame_1/DoAction
    #[command(after_help = "Examples:
  lumen-swf-cli as2 movie.swf frame_1/DoAction")]
    As2 { file: PathBuf, name: String },
    /// Replace characters (by id) with files, or scripts (by name) with ActionScript or .pcode,
    /// one TARGET DATA pair after another
    #[command(after_help = "Examples:
  lumen-swf-cli replace in.swf out.swf 4 image.png
  lumen-swf-cli replace in.swf out.swf 7 shape.svg
  lumen-swf-cli replace in.swf out.swf 2 font.ttf --chars \"àéü€\"
  lumen-swf-cli replace in.swf out.swf frame_1/DoAction script.as
  lumen-swf-cli replace in.swf out.swf com.example.Main Main.as
  lumen-swf-cli replace in.swf out.swf com.example.Main Main.as com.example.Helper Helper.as
  lumen-swf-cli replace in.swf out.swf com.example.Main method.pcode --method foo
  lumen-swf-cli replace in.swf out.swf 12/3 body.bin --raw")]
    Replace {
        input: PathBuf,
        output: PathBuf,
        /// TARGET DATA, repeated to replace several things in one run
        #[arg(num_args = 2.., required = true, value_names = ["TARGET", "DATA"])]
        pairs: Vec<String>,
        /// The AS3 method to replace, as named by `pcode --method`
        #[arg(long)]
        method: Option<String>,
        /// Replace the raw body of the tag at path TARGET, such as 12 or 12/3
        #[arg(long)]
        raw: bool,
        /// Characters to add to a DefineFont2/3 from the font file, besides those it has
        #[arg(long)]
        chars: Option<String>,
    },
    /// Add a new AS3 class (or other definition) by full name, compiled from ActionScript
    #[command(after_help = "Examples:
  lumen-swf-cli add-script in.swf out.swf ui.Panel Panel.as
  lumen-swf-cli add-script in.swf out.swf Helper Helper.as --tag 12")]
    AddScript {
        input: PathBuf,
        output: PathBuf,
        name: String,
        source: PathBuf,
        /// The DoABC tag to add it to, by path such as 12; by default the one with the most scripts
        #[arg(long)]
        tag: Option<String>,
    },
    /// List the SWFs in a ZIP, SWC or any other file, or extract them into OUTDIR
    #[command(after_help = "Examples:
  lumen-swf-cli bundle game.exe
  lumen-swf-cli bundle game.exe outdir")]
    Bundle { file: PathBuf, outdir: Option<PathBuf> },
    /// Export an AS3 SWF as an SWC library
    #[command(after_help = "Examples:
  lumen-swf-cli swc movie.swf movie.swc
  lumen-swf-cli swc movie.swf movie.swc --no-deps")]
    Swc {
        input: PathBuf,
        output: PathBuf,
        /// Leave the dependencies out of catalog.xml
        #[arg(long)]
        no_deps: bool,
    },
    /// Convert a SWF to an XFL folder (or a zipped FLA with --compressed), named after OUTPUT.fla
    #[command(after_help = "Examples:
  lumen-swf-cli xfl movie.swf movie.fla
  lumen-swf-cli xfl movie.swf movie.fla --compressed --version cs6")]
    Xfl {
        input: PathBuf,
        output: PathBuf,
        /// cs5, cs5.5, cs6 or cc (AS1/2 SWFs need cs6 or older)
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        compressed: bool,
        /// Skip the .as files next to the document
        #[arg(long)]
        no_scripts: bool,
    },
    /// Convert a SWF to an Iggy file, skipping what Iggy cannot store (warnings go to stderr)
    #[command(after_help = "Examples:
  lumen-swf-cli swf2iggy movie.swf movie.iggy
  lumen-swf-cli swf2iggy movie.swf movie.iggy --variant 32")]
    Swf2iggy {
        input: PathBuf,
        output: PathBuf,
        /// 64, 32 or 32_legacy
        #[arg(long, default_value = "64")]
        variant: String,
    },
    /// Convert an Iggy file to a SWF
    #[command(after_help = "Examples:
  lumen-swf-cli iggy2swf movie.iggy movie.swf")]
    Iggy2swf { input: PathBuf, output: PathBuf },
    /// Print a shared object (.sol) as AMF text, or with --set store edited text in OUT
    #[command(after_help = "Examples:
  lumen-swf-cli sol data.sol
  lumen-swf-cli sol data.sol --set data.txt --out edited.sol")]
    Sol {
        file: PathBuf,
        #[arg(long, requires = "out")]
        set: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Print one AMF3 value (such as ByteArray.writeObject output) as AMF text
    #[command(after_help = "Examples:
  lumen-swf-cli amf value.bin")]
    Amf { file: PathBuf },
    /// Rewrite every AS3 method with obfuscation traps removed
    #[command(after_help = "Examples:
  lumen-swf-cli deobfuscate in.swf out.swf
  lumen-swf-cli deobfuscate in.swf out.swf --dead-code
  lumen-swf-cli deobfuscate in.swf out.swf --group-parts")]
    Deobfuscate {
        input: PathBuf,
        output: PathBuf,
        /// Only remove unreachable code
        #[arg(long, conflicts_with = "group_parts")]
        dead_code: bool,
        /// Move blocks reached by a single jump to where they are jumped to
        #[arg(long)]
        group_parts: bool,
    },
    /// Write an uncompressed copy (also removes Harman encryption)
    #[command(after_help = "Examples:
  lumen-swf-cli decompress in.swf out.swf")]
    Decompress { input: PathBuf, output: PathBuf },
    /// Recompress with zlib, lzma or abc
    #[command(after_help = "Examples:
  lumen-swf-cli compress in.swf out.swf --format lzma
  lumen-swf-cli compress in.swf out.swf --format zlib --encrypt")]
    Compress {
        input: PathBuf,
        output: PathBuf,
        #[arg(long, default_value = "zlib")]
        format: String,
        /// Apply Harman AIR encryption
        #[arg(long)]
        encrypt: bool,
    },
}

/// mxmlc's command line: `-name=value`, `-name+=value`, or `-name` followed by its values, with the source to
/// compile last. With an SDK (`+flexlib=<frameworks>` or `FLEX_HOME`) and no `-load-config=`, the SDK's
/// `flex-config.xml` applies first, as mxmlc's default `-load-config` does. Returns the options, the output path and
/// the configuration files loaded.
fn mxmlc_options(args: &[String]) -> Result<(lumen::asc::flex2::ApplicationOptions, PathBuf, Vec<PathBuf>)> {
    let args_all = args;
    use lumen::asc::flex2::compiler::file_configurator;
    let mut flexlib: Option<PathBuf> = std::env::var_os("FLEX_HOME").map(|h| PathBuf::from(h).join("frameworks"));
    let mut configs: Option<Vec<PathBuf>> = None;
    let mut extra_configs: Vec<PathBuf> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    for a in args {
        if let Some(v) = a.strip_prefix("+flexlib=") {
            flexlib = Some(PathBuf::from(v));
        } else if let Some(v) = a.strip_prefix("-load-config+=").or_else(|| a.strip_prefix("--load-config+=")) {
            extra_configs.push(PathBuf::from(v));
        } else if let Some(v) = a.strip_prefix("-load-config=").or_else(|| a.strip_prefix("--load-config=")) {
            configs = Some(if v.is_empty() { Vec::new() } else { vec![PathBuf::from(v)] });
        } else {
            rest.push(a.clone());
        }
    }
    let mut o = lumen::asc::flex2::ApplicationOptions::default();
    let mut loaded = Vec::new();
    // DefaultsConfigurator's locale and resource-bundle defaults apply even with -load-config= and no SDK.
    o.flex.locales = vec!["en_US".to_string()];
    o.flex.use_resource_bundle_metadata = true;
    let flex_mode = flexlib.is_some() && configs.as_ref().is_none_or(|c| !c.is_empty());
    if let Some(fw) = &flexlib {
        let files = configs.clone().unwrap_or_else(|| vec![fw.join("flex-config.xml")]);
        file_configurator::load_defaults(&mut o, fw);
        for f in files.iter().chain(extra_configs.iter()) {
            file_configurator::load(&mut o, f, fw).map_err(|e| anyhow!("unable to open '{}': {e}", f.display()))?;
            loaded.push(f.clone());
        }
    } else if configs.as_ref().is_some_and(|c| !c.is_empty()) || !extra_configs.is_empty() {
        return Err(anyhow!("-load-config with a file needs the SDK: pass +flexlib=<sdk>/frameworks or set FLEX_HOME"));
    }
    let mut output = None;
    let mut files = Vec::new();
    let mut keep_generated = false;
    let mut keep_signatures = false;
    let mut signature_directory: Option<String> = None;
    let args = &rest;
    let mut i = 0;
    let flag = |v: &str| -> Result<bool> {
        match v {
            "" | "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(anyhow!("'{v}' is not a valid boolean")),
        }
    };
    fn set<T>(dst: &mut Vec<T>, append: bool, items: impl IntoIterator<Item = T>) {
        if !append {
            dst.clear();
        }
        dst.extend(items);
    }
    let paths = |v: Vec<String>| v.into_iter().map(PathBuf::from).collect::<Vec<_>>();
    // A library-path directory without a catalog.xml stands for its .swc files, as SwcCache.getSwcs reads it.
    let swcs = |v: Vec<String>| -> Vec<PathBuf> {
        let mut out = Vec::new();
        for p in v.into_iter().map(PathBuf::from) {
            if p.is_dir() && !p.join("catalog.xml").exists() {
                if let Ok(rd) = std::fs::read_dir(&p) {
                    for e in rd.flatten() {
                        let lower = e.file_name().to_string_lossy().to_lowercase();
                        if e.path().is_file() && lower.ends_with(".swc") {
                            out.push(e.path());
                        }
                    }
                }
            } else {
                out.push(p);
            }
        }
        out
    };
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        let Some(opt) = arg.strip_prefix('-') else {
            files.push(PathBuf::from(arg));
            continue;
        };
        let opt = opt.trim_start_matches('-');
        let append = opt.contains("+=");
        let (name, inline) = match opt.split_once("+=").or_else(|| opt.split_once('=')) {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (opt, None),
        };
        let name = name.strip_prefix("compiler.").unwrap_or(name);
        let mut take = |n: usize, list: bool| -> Vec<String> {
            if let Some(v) = &inline {
                return if list || n > 1 { v.split(',').filter(|s| !s.is_empty()).map(String::from).collect() } else { vec![v.clone()] };
            }
            let mut out = Vec::new();
            while i < args.len() && (list || out.len() < n) && !args[i].starts_with('-') {
                out.push(args[i].clone());
                i += 1;
            }
            out
        };
        let on = |inline: Option<String>| flag(&inline.unwrap_or_default());
        match name {
            "source-path" | "sp" => set(&mut o.source_path, append, paths(take(0, true))),
            "library-path" | "l" => set(&mut o.library_path, append, swcs(take(0, true))),
            "external-library-path" | "el" => set(&mut o.external_library_path, append, swcs(take(0, true))),
            "include-libraries" => set(&mut o.flex.include_libraries, append, swcs(take(0, true))),
            "includes" => set(&mut o.flex.includes, append, take(0, true)),
            "output" | "o" => output = take(1, false).pop().map(PathBuf::from),
            "target-player" => o.target_player = take(1, false).pop().unwrap_or_default(),
            "swf-version" => o.swf_version = take(1, false).pop().unwrap_or_default().parse()?,
            "default-size" => {
                let v = take(2, false);
                let [w, h] = v.as_slice() else { return Err(anyhow!("-default-size takes a width and a height")) };
                o.default_size = (w.parse()?, h.parse()?);
            }
            "default-frame-rate" => o.default_frame_rate = take(1, false).pop().unwrap_or_default().parse()?,
            "default-background-color" => {
                let v = take(1, false).pop().unwrap_or_default();
                o.default_background_color = match v.strip_prefix("0x").or_else(|| v.strip_prefix('#')) {
                    Some(h) => i32::from_str_radix(h, 16)?,
                    None => v.parse()?,
                };
            }
            "define" => {
                let v = take(2, false);
                match v.as_slice() {
                    [n, val] => o.defines.push((n.clone(), val.clone())),
                    [nv] => {
                        let (n, val) = nv.split_once(',').ok_or_else(|| anyhow!("-define takes NAMESPACE::name,value"))?;
                        o.defines.push((n.to_string(), val.to_string()));
                    }
                    _ => return Err(anyhow!("-define takes NAMESPACE::name,value")),
                }
            }
            "locale" => set(&mut o.flex.locales, append, take(0, true)),
            "theme" => set(&mut o.css.theme, append, paths(take(0, true))),
            "defaults-css-url" => o.css.defaults_css_url = take(1, false).pop().map(PathBuf::from),
            "namespace" | "namespaces.namespace" => {
                let v = take(2, false);
                let [uri, manifest] = v.as_slice() else { return Err(anyhow!("-namespace takes a URI and a manifest")) };
                if !append {
                    o.css.namespaces.clear();
                }
                o.css.namespaces.push((uri.clone(), vec![PathBuf::from(manifest)]));
            }
            "debug" => o.debug = on(inline)?,
            "strict" => o.strict = on(inline)?,
            "optimize" => o.optimize = on(inline)?,
            "omit-trace-statements" => o.omit_trace_statements = on(inline)?,
            "warnings" | "show-actionscript-warnings" => o.warnings = on(inline)?,
            "compress" => o.compress = on(inline)?,
            "accessible" => o.flex.accessible = on(inline)?,
            "show-binding-warnings" => o.flex.show_binding_warnings = on(inline)?,
            "show-deprecation-warnings" => o.flex.show_deprecation_warnings = on(inline)?,
            "verbose-stacktraces" => o.flex.verbose_stacktraces = on(inline)?,
            "use-network" => o.flex.use_network = on(inline)?,
            "allow-source-path-overlap" => o.flex.allow_source_path_overlap = on(inline)?,
            "keep-all-type-selectors" => o.css.keep_all_type_selectors = on(inline)?,
            "show-unused-type-selector-warnings" => o.css.show_unused_type_selector_warnings = on(inline)?,
            "keep-generated-actionscript" => keep_generated = on(inline)?,
            "static-link-runtime-shared-libraries" => {
                o.flex.static_link_rsl = on(inline)?;
                if o.flex.static_link_rsl {
                    o.flex.rsl_path_info.clear();
                }
            }
            n if n.starts_with("warn-") => {
                let v = on(inline)?;
                o.flex.warn.push((n["warn-".len()..].to_string(), v));
            }
            "incremental" => o.incremental = on(inline)?,
            "swc-checksum" => o.swc_checksum = on(inline)?,
            "disable-incremental-optimizations" => o.disable_incremental_optimizations = on(inline)?,
            "keep-generated-signatures" => keep_signatures = on(inline)?,
            "signature-directory" => signature_directory = take(1, false).pop(),
            "fonts.local-fonts-snapshot" => {
                let p = take(1, false).pop().map(PathBuf::from).filter(|p| p.exists());
                o.flex.fonts.local_fonts_snapshot = p.map(|p| lumen::asc::flex2::compiler::transcoder::local_name(&p));
            }
            "fonts.managers" => set(o.flex.fonts.managers.get_or_insert_with(Vec::new), append, take(0, true)),
            "fonts.advanced-anti-aliasing" | "fonts.flash-type" => o.flex.fonts.flash_type = on(inline)?,
            "fonts.max-cached-fonts" => o.flex.fonts.max_cached_fonts = take(1, false).pop(),
            "fonts.max-glyphs-per-face" => o.flex.fonts.max_glyphs_per_face = take(1, false).pop(),
            "fonts.local-font-paths" => {
                let v = take(0, true).into_iter().map(PathBuf::from).filter(|p| p.exists()).map(|p| lumen::asc::flex2::compiler::transcoder::local_name(&p));
                set(o.flex.fonts.local_font_paths.get_or_insert_with(Vec::new), append, v);
            }
            "fonts.languages.language-range" => {
                let v = take(2, false);
                let [lang, range] = v.as_slice() else { return Err(anyhow!("-compiler.fonts.languages.language-range takes a language and a range")) };
                o.flex.fonts.set_language_range(lang, range);
            }
            "show-shadowed-device-font-warnings" => o.flex.show_shadowed_device_font_warnings = on(inline)?,
            "compatibility-version" | "mxml.compatibility-version" => {
                let n: Vec<i32> = take(1, false).pop().unwrap_or_default().split('.').map(|p| p.parse().unwrap_or(0)).collect();
                o.css.compatibility_version = Some((n.first().copied().unwrap_or(0), n.get(1).copied().unwrap_or(0), n.get(2).copied().unwrap_or(0)));
                if n.first().copied().unwrap_or(0) <= 3 {
                    o.css.qualified_type_selectors = false;
                }
            }
            _ => return Err(anyhow!("unknown configuration variable '{name}'")),
        }
    }
    let main = files.pop().ok_or_else(|| anyhow!("a source file to compile is required"))?;
    if !files.is_empty() {
        return Err(anyhow!("only one source file can be compiled"));
    }
    if keep_generated {
        // ToolsConfiguration.createOutputDirectory: beside -output, else beside the source.
        let parent = match &output {
            Some(out) => out.parent().map(Path::to_path_buf),
            None => main.parent().map(Path::to_path_buf),
        };
        let dir = parent.filter(|p| !p.as_os_str().is_empty()).unwrap_or_default().join("generated");
        let _ = std::fs::create_dir_all(&dir);
        o.generated_directory = Some(std::fs::canonicalize(&dir).map(|d| PathBuf::from(d.display().to_string().trim_start_matches(r"\\?\"))).unwrap_or(dir));
    }
    if !flex_mode {
        o.playerglobal = o.external_library_path.is_empty();
    }
    let output = output.unwrap_or_else(|| PathBuf::from(lumen::asc::flex2::compiler::source::canonical_path(&main)).with_extension("swf"));
    if keep_signatures {
        // ToolsConfiguration.createOutputDirectory: beside -output.
        let dir = signature_directory.unwrap_or_else(|| "generated-signatures".to_string());
        let dir = if Path::new(&dir).is_absolute() { PathBuf::from(&dir) } else { output.parent().map(Path::to_path_buf).unwrap_or_default().join(&dir) };
        let _ = std::fs::create_dir_all(&dir);
        o.signature_directory = Some(lumen::asc::flex2::compiler::source::canonical_path(&dir));
    }
    if o.incremental {
        // FileUtil.openFile(name, true): the absolute, not canonical, path.
        let abs = if output.is_absolute() { output.clone() } else { std::env::current_dir().unwrap_or_default().join(&output) };
        o.output = Some(abs);
        let fw = std::env::var_os("FLEX_HOME").map(|h| PathBuf::from(h).join("frameworks"));
        if let Ok(b) = lumen::asc::flex2::compiler::configuration_buffer::ConfigurationBuffer::mxmlc(args_all, fw.as_deref()) {
            o.checksum_ts = b.checksum_ts();
            o.link_checksum_ts = b.link_checksum_ts();
        }
    }
    o.main = main;
    Ok((o, output, loaded))
}

fn open(path: &PathBuf) -> Result<Swf> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(lumen::bundle::open_swf(path, &data)?)
}

/// One diff input: the file held open (its handle anchors the identity checks below). The
/// bytes are read through the handle and released right after parsing.
struct Input {
    path: PathBuf,
    handle: std::fs::File,
}

impl Input {
    fn open(path: &PathBuf) -> Result<Self> {
        let handle = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
        Ok(Self { path: path.clone(), handle })
    }

    fn parse(&self) -> Result<Swf> {
        let mut data = Vec::new();
        (&self.handle).read_to_end(&mut data).with_context(|| format!("reading {}", self.path.display()))?;
        Ok(Swf::parse(&data)?)
    }
}

#[cfg(unix)]
type FileId = (u64, u64);

#[cfg(windows)]
type FileId = (u32, u64);

#[cfg(unix)]
fn file_identity(file: &std::fs::File) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(unix)]
fn path_identity(path: &Path) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
mod file_id {
    #![allow(non_snake_case)]
    use std::io;
    use std::os::windows::io::AsRawHandle;

    /// The official 13-DWORD `BY_HANDLE_FILE_INFORMATION` (52 bytes, aligned 4).
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ByHandleFileInformation {
        dwFileAttributes: u32,
        ftCreationTime: [u32; 2],
        ftLastAccessTime: [u32; 2],
        ftLastWriteTime: [u32; 2],
        dwVolumeSerialNumber: u32,
        nFileSizeHigh: u32,
        nFileSizeLow: u32,
        nNumberOfLinks: u32,
        nFileIndexHigh: u32,
        nFileIndexLow: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(handle: *mut core::ffi::c_void, info: *mut ByHandleFileInformation) -> i32;
    }

    /// Volume serial plus 64-bit file index: the identity Windows uses for hard links. An
    /// unknown identity (the kernel call failed) is an error, never a "different" verdict.
    pub fn identity(file: &std::fs::File) -> io::Result<(u32, u64)> {
        let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
        // SAFETY: `file` holds a valid, open kernel handle for the duration of the call
        // (it is not closed or moved), and `info` is a valid, writable buffer of exactly
        // `ByHandleFileInformation`'s layout.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as *mut _, info.as_mut_ptr()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the kernel returned success, so it initialized the documented fields of
        // the structure.
        let info = unsafe { info.assume_init() };
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Ok((info.dwVolumeSerialNumber, index))
    }
}

#[cfg(windows)]
fn file_identity(file: &std::fs::File) -> io::Result<FileId> {
    file_id::identity(file)
}

#[cfg(windows)]
fn path_identity(path: &Path) -> io::Result<FileId> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new().access_mode(0).open(path)?;
    file_id::identity(&file)
}

fn handles_alias(a: &std::fs::File, b: &std::fs::File) -> io::Result<bool> {
    Ok(file_identity(a)? == file_identity(b)?)
}

/// Whether two paths currently resolve to the same physical file, without writing to either.
/// Unix reads `(dev, ino)` from the path metadata. Windows opens metadata-only handles
/// (`access_mode(0)`) for both paths and compares their kernel file identities, so a hard
/// link (including a write-only target) is caught before any input is read or parsed. A
/// handle that cannot be opened (the output does not exist yet) reads "different":
/// `open_output` later re-verifies through the real handle.
fn same_path_file(a: &Path, b: &Path) -> bool {
    matches!((path_identity(a), path_identity(b)), (Ok(x), Ok(y)) if x == y)
}

/// Whether the opened output handle is the same physical file as one of the opened inputs.
/// Canonical paths catch case variants, 8.3 names, relative paths, symlinks and directory
/// junctions; when the canonical paths differ (two hard links to one file do), the kernel
/// file identity decides. Identity queries failing is an error, not a "different" verdict.
fn output_hits_input(out: &Path, inputs: &[&Input], handle: &std::fs::File) -> io::Result<bool> {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let out_canon = canon(out);
    for input in inputs {
        if out_canon == canon(&input.path) {
            return Ok(true);
        }
        if handles_alias(handle, &input.handle)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn output_not_regular(out: &Path) -> anyhow::Error {
    anyhow!("output '{}' is not a regular file; refusing to write", out.display())
}

fn existing_output_permissions(out: &Path) -> Result<Option<std::fs::Permissions>> {
    match std::fs::metadata(out) {
        Ok(meta) if meta.is_dir() => Err(anyhow!("output '{}' is a directory; expected a file", out.display())),
        Ok(meta) if !meta.is_file() => Err(output_not_regular(out)),
        Ok(meta) => Ok(Some(meta.permissions())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("checking output '{}'", out.display())),
    }
}

/// Verifies an existing destination before any temporary file is created (and again before
/// committing). Opening with `truncate(false)` binds the alias/visual verdict to the opened
/// handle; metadata failures are errors, never a "regular" verdict.
fn check_output_destination(
    out: &Path,
    inputs: &[&Input],
    visuals: &std::collections::BTreeMap<FileId, PathBuf>,
) -> Result<Option<std::fs::Permissions>> {
    let permissions = existing_output_permissions(out)?;
    if permissions.is_some() {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(false)
            .open(out)
            .with_context(|| format!("opening output {}", out.display()))?;
        let meta = file.metadata().with_context(|| format!("checking output {}", out.display()))?;
        if !meta.is_file() {
            return Err(output_not_regular(out));
        }
        if output_hits_input(out, inputs, &file)
            .with_context(|| format!("checking {} against the inputs", out.display()))?
        {
            return Err(anyhow!("output '{}' is the same file as an input; refusing to overwrite it", out.display()));
        }
        // A dangling report symlink may only start resolving once its PNG has been written.
        if !visuals.is_empty() {
            let out_id = file_identity(&file).with_context(|| format!("checking {}", out.display()))?;
            if let Some(path) = visuals.get(&out_id) {
                return Err(anyhow!("output '{}' conflicts with visual '{}'", out.display(), path.display()));
            }
        }
        Ok(Some(meta.permissions()))
    } else {
        Ok(None)
    }
}

fn create_output_temp(target: &Path) -> Result<(PathBuf, std::fs::File)> {
    static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    for _ in 0..64 {
        let nonce = NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!(".lumen-{}-{}.tmp", std::process::id(), nonce);
        let temp = parent.join(name);
        if temp.file_name() == target.file_name() {
            continue;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("creating temporary output for {}", target.display()));
            }
        }
    }
    Err(anyhow!("could not create a temporary output for {}", target.display()))
}

/// A same-directory temporary file that replaces the destination only after its complete
/// contents were written and flushed. Dropping an uncommitted output removes the temporary
/// file and leaves any existing destination untouched.
#[derive(Debug)]
struct StagedOutput {
    target: PathBuf,
    temp: PathBuf,
    writer: Option<io::BufWriter<std::fs::File>>,
    permissions: Option<std::fs::Permissions>,
    committed: bool,
}

impl StagedOutput {
    fn identity(&self) -> io::Result<FileId> {
        match &self.writer {
            Some(writer) => file_identity(writer.get_ref()),
            None => Err(io::Error::new(io::ErrorKind::BrokenPipe, "staged output is already closed")),
        }
    }
}

impl Write for StagedOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.writer.as_mut() {
            Some(writer) => writer.write(buf),
            None => Err(io::Error::new(io::ErrorKind::BrokenPipe, "staged output is already closed")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.writer.as_mut() {
            Some(writer) => writer.flush(),
            None => Err(io::Error::new(io::ErrorKind::BrokenPipe, "staged output is already closed")),
        }
    }
}

impl Drop for StagedOutput {
    fn drop(&mut self) {
        if !self.committed {
            drop(self.writer.take());
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

/// Opens a regular destination for staged writing after verifying it against inputs and
/// already-written visuals. Non-regular files are rejected before opening, so devices and
/// FIFOs can neither block nor consume the report.
fn open_output(
    out: &Path,
    inputs: &[&Input],
    visuals: &std::collections::BTreeMap<FileId, PathBuf>,
) -> Result<StagedOutput> {
    let permissions = check_output_destination(out, inputs, visuals)?;
    let (temp, file) = create_output_temp(out)?;
    Ok(StagedOutput {
        target: out.to_path_buf(),
        temp,
        writer: Some(io::BufWriter::new(file)),
        permissions,
        committed: false,
    })
}

/// Flushes the staged bytes, re-verifies the destination (catching a path swapped to an
/// input/visual or non-regular file while writing), preserves the destination's permissions
/// where it already existed, and only then commits with a same-directory rename.
fn commit_output(
    mut out: StagedOutput,
    inputs: &[&Input],
    visuals: &std::collections::BTreeMap<FileId, PathBuf>,
) -> Result<()> {
    let target = &out.target;
    let mut writer = out.writer.take().context("staged output is already closed")?;
    writer.flush().with_context(|| format!("writing {}", target.display()))?;
    let current = check_output_destination(target, inputs, visuals)?;
    if let Some(permissions) = current.or_else(|| out.permissions.take()) {
        writer.get_ref().set_permissions(permissions)
            .with_context(|| format!("setting permissions on temporary output for {}", target.display()))?;
    }
    drop(writer);
    std::fs::rename(&out.temp, target).with_context(|| format!("writing {}", target.display()))?;
    out.committed = true;
    Ok(())
}

fn fold_name_for_fs(name: &str, case_insensitive: bool, strip_win_trailing: bool) -> String {
    let name = if strip_win_trailing {
        name.trim_end_matches(['.', ' '])
    } else {
        name
    };
    if case_insensitive {
        name.to_lowercase()
    } else {
        name.to_owned()
    }
}

fn same_fs_name(a: &std::ffi::OsStr, b: &std::ffi::OsStr, case_insensitive: bool, strip_win_trailing: bool) -> bool {
    if a == b {
        return true;
    }
    if !case_insensitive && !strip_win_trailing {
        return false;
    }
    match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) => {
            let a_trimmed = if strip_win_trailing { a.trim_end_matches(['.', ' ']) } else { a };
            let b_trimmed = if strip_win_trailing { b.trim_end_matches(['.', ' ']) } else { b };
            if case_insensitive {
                a_trimmed.to_lowercase() == b_trimmed.to_lowercase()
                    || a_trimmed.to_uppercase() == b_trimmed.to_uppercase()
            } else {
                a_trimmed == b_trimmed
            }
        }
        _ => a.eq_ignore_ascii_case(b),
    }
}

fn same_path_component(
    a: std::path::Component<'_>,
    b: std::path::Component<'_>,
    case_insensitive: bool,
    strip_win_trailing: bool,
) -> bool {
    use std::path::Component;
    match (a, b) {
        (Component::Normal(a), Component::Normal(b)) => {
            same_fs_name(a, b, case_insensitive, strip_win_trailing)
        }
        (Component::Prefix(a), Component::Prefix(b)) => {
            a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
        }
        _ => a == b,
    }
}

fn same_parent_dir(a: Option<&Path>, b: Option<&Path>, case_insensitive: bool, strip_win_trailing: bool) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            let mut ac = a.components();
            let mut bc = b.components();
            loop {
                match (ac.next(), bc.next()) {
                    (Some(x), Some(y)) => {
                        if !same_path_component(x, y, case_insensitive, strip_win_trailing) {
                            return false;
                        }
                    }
                    (None, None) => return true,
                    _ => return false,
                }
            }
        }
        (None, None) => true,
        _ => false,
    }
}

/// Resolve a destination path the way the OS does: existing components are canonicalized
/// (following symlinks) as they are walked, and `..` pops the component that was actually
/// reached. Lexically collapsing `..` before resolving a symlink parent would disagree with
/// the OS for paths like `link/../vis/file` when `link` points to another directory. Missing
/// trailing components stay as written so an output file that does not exist yet can still be
/// compared with the export visuals directory.
fn normalize_destination_path(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("reading current directory")?
            .join(path)
    };
    let mut resolved = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            other => {
                resolved.push(other.as_os_str());
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
            }
        }
    }
    if resolved.as_os_str().is_empty() {
        return Ok(abs);
    }
    Ok(resolved)
}

fn path_equals_or_is_ancestor(candidate: &Path, target: &Path) -> bool {
    let case_insensitive = cfg!(any(windows, target_os = "macos"));
    let strip_win_trailing = cfg!(windows);
    let cand_comps: Vec<_> = candidate.components().collect();
    let target_comps: Vec<_> = target.components().collect();
    if cand_comps.is_empty() || cand_comps.len() > target_comps.len() {
        return false;
    }
    cand_comps
        .into_iter()
        .zip(target_comps)
        .all(|(a, b)| same_path_component(a, b, case_insensitive, strip_win_trailing))
}

/// Validates output destinations before parsing or comparing either input.
fn validate_diff_destinations(out: Option<&Path>, export_visuals: Option<&Path>) -> Result<()> {
    if let Some(out) = out {
        if out.as_os_str().is_empty() {
            return Err(anyhow!("output path must not be empty"));
        }
        match std::fs::metadata(out) {
            Ok(meta) if meta.is_dir() => {
                return Err(anyhow!("output '{}' is a directory; expected a file", out.display()));
            }
            Ok(meta) if !meta.is_file() => {
                return Err(anyhow!(
                    "output '{}' is not a regular file; refusing to write",
                    out.display()
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound || err.kind() == io::ErrorKind::NotADirectory => {}
            Err(err) => {
                return Err(err).with_context(|| format!("checking output '{}'", out.display()));
            }
        }
        let parent = out.parent().filter(|path| !path.as_os_str().is_empty());
        if let Some(parent) = parent.filter(|path| !path.is_dir()) {
            return Err(anyhow!("output parent '{}' is not an existing directory", parent.display()));
        }
    }
    if let Some(dir) = export_visuals {
        if dir.as_os_str().is_empty() {
            return Err(anyhow!("export visuals path must not be empty"));
        }
        if dir.to_str().is_none() {
            return Err(anyhow!(
                "export visuals path '{}' is not valid UTF-8 and cannot be represented accurately in diff output",
                dir.display()
            ));
        }
        for ancestor in dir.ancestors() {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            match std::fs::metadata(ancestor) {
                Ok(meta) if meta.is_dir() => break,
                Ok(_) => {
                    if ancestor == dir {
                        return Err(anyhow!(
                            "export visuals path '{}' is an existing file; expected a directory",
                            dir.display()
                        ));
                    }
                    return Err(anyhow!(
                        "export visuals path '{}' has existing file ancestor '{}'; expected a directory",
                        dir.display(),
                        ancestor.display()
                    ));
                }
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound
                        || err.kind() == io::ErrorKind::NotADirectory =>
                {
                    if std::fs::symlink_metadata(ancestor).is_ok() {
                        return Err(anyhow!(
                            "export visuals path '{}' conflicts with existing non-directory '{}'",
                            dir.display(),
                            ancestor.display()
                        ));
                    }
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("checking export visuals path '{}'", ancestor.display())
                    });
                }
            }
        }
    }
    if let (Some(out), Some(dir)) = (out, export_visuals) {
        let out_norm = normalize_destination_path(out)?;
        let dir_norm = normalize_destination_path(dir)?;
        if same_path_file(out, dir) || path_equals_or_is_ancestor(&out_norm, &dir_norm) {
            return Err(anyhow!(
                "output '{}' conflicts with export visuals directory '{}'",
                out.display(),
                dir.display()
            ));
        }
    }
    Ok(())
}

fn same_visual_name_for_platform(
    visual: &Path,
    report: &Path,
    case_insensitive: bool,
    strip_win_trailing: bool,
) -> bool {
    if visual == report {
        return true;
    }
    if !case_insensitive && !strip_win_trailing {
        return false;
    }
    if !same_parent_dir(visual.parent(), report.parent(), case_insensitive, strip_win_trailing) {
        return false;
    }
    match (visual.file_name(), report.file_name()) {
        (Some(a), Some(b)) => same_fs_name(a, b, case_insensitive, strip_win_trailing),
        _ => same_fs_name(
            visual.as_os_str(),
            report.as_os_str(),
            case_insensitive,
            strip_win_trailing,
        ),
    }
}

fn same_visual_name(visual: &Path, report: &Path) -> bool {
    same_visual_name_for_platform(
        visual,
        report,
        cfg!(any(windows, target_os = "macos")),
        cfg!(windows),
    )
}

fn allocate_cli_visual_stem(
    key: &str,
    used: &mut std::collections::BTreeSet<String>,
    folded_used: &mut std::collections::BTreeSet<String>,
) -> String {
    let base = unique_visual_stem(key, used);
    let mut stem = base.clone();
    let mut ordinal = 1u64;
    while !folded_used.insert(fold_name_for_fs(&stem, true, true)) {
        ordinal += 1;
        stem = format!("{base}_{ordinal}");
        used.insert(stem.trim_end_matches(['.', ' ']).to_ascii_lowercase());
    }
    stem
}

#[derive(Default)]
struct ExportedVisuals {
    stems: std::collections::BTreeMap<String, String>,
    written: std::collections::BTreeMap<FileId, PathBuf>,
}

/// Writes `<stem>.old.png` and `<stem>.new.png` for every changed image before report
/// rendering. Only a pair that was completely written enters the returned asset-key mapping:
/// skipped decodes and failed runs can therefore neither claim a collision suffix nor leave a
/// report pointing at a PNG that does not exist.
fn export_visuals(
    dir: &Path,
    out: Option<&Path>,
    inputs: &[&Input],
    old: &Swf,
    new: &Swf,
    report: &lumen::diff::DiffReport,
    pool: &lumen::abc::decomp::BigStackPool,
) -> Result<ExportedVisuals> {
    let visuals = pool.install(|| lumen::diff::render_visual_diffs(old, new, report));
    let mut exported = ExportedVisuals::default();
    if visuals.is_empty() {
        return Ok(exported);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // Two successful keys can sanitize to one stem (`images:1` and `images_1`), or fold to the
    // same name on Unicode case-insensitive volumes (`Ä` and `ä`); a decode that was skipped in
    // the library has no job here and consumes no suffix.
    let mut used = std::collections::BTreeSet::new();
    let mut folded_used = std::collections::BTreeSet::new();
    let report_path = out.map(|p| {
        let parent = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        std::fs::canonicalize(parent).map(|dir| dir.join(p.file_name().unwrap_or_default()))
    }).transpose()?;
    let dir = std::fs::canonicalize(dir)?;
    let input_ids: Vec<(FileId, &Path)> = inputs
        .iter()
        .map(|input| {
            let id = file_identity(&input.handle)
                .with_context(|| format!("checking {}", input.path.display()))?;
            Ok((id, input.path.as_path()))
        })
        .collect::<Result<_>>()?;
    let mut planned: Vec<(lumen::diff::VisualDiff, String)> = Vec::with_capacity(visuals.len());
    let mut existing = std::collections::BTreeMap::new();
    for visual in visuals {
        let stem = allocate_cli_visual_stem(&visual.key, &mut used, &mut folded_used);
        for suffix in ["old", "new"] {
            let path = dir.join(format!("{stem}.{suffix}.png"));
            // Reject linked or volume-aliased outputs and input collisions before writing the
            // first PNG. The opened handle is checked again against already-written files below.
            match path_identity(&path) {
                Ok(id) => {
                    if input_ids.iter().any(|(in_id, _)| *in_id == id) {
                        return Err(anyhow!(
                            "output '{}' is the same file as an input; refusing to overwrite it",
                            path.display()
                        ));
                    }
                    if let Some(other) = existing.insert(id, path.clone()) {
                        return Err(anyhow!("visual outputs '{}' and '{}' are the same file", other.display(), path.display()));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
            }
            if let Some((raw_out, report)) = out.zip(report_path.as_deref()) {
                if same_visual_name(&path, report)
                    || same_path_file(&path, report)
                    || same_path_file(&path, raw_out)
                {
                    return Err(anyhow!("report output conflicts with visual '{}'", path.display()));
                }
            }
        }
        let prev = exported.stems.insert(visual.key.clone(), stem.clone());
        debug_assert!(prev.is_none(), "duplicate visual key {}", visual.key);
        planned.push((visual, stem));
    }
    for (visual, stem) in planned {
        for (suffix, png) in [("old", &visual.old_png), ("new", &visual.new_png)] {
            let path = dir.join(format!("{stem}.{suffix}.png"));
            let mut file = open_output(&path, inputs, &exported.written)?;
            file.write_all(png).with_context(|| format!("writing {}", path.display()))?;
            let id = file.identity().with_context(|| format!("checking {}", path.display()))?;
            commit_output(file, inputs, &exported.written)?;
            exported.written.insert(id, path);
        }
    }
    Ok(exported)
}

fn abcs(swf: &Swf) -> Vec<(Vec<usize>, lumen::abc::Abc)> {
    let mut out = Vec::new();
    swf.walk(|path, t| {
        if let Some((data, _)) = lumen::abc::tag_abc(t) {
            match lumen::abc::Abc::parse(data) {
                Ok(abc) => out.push((path.to_vec(), abc)),
                Err(e) => eprintln!("tag {path:?}: {e}"),
            }
        }
    });
    out
}

fn as2_scripts(swf: &Swf) -> Vec<(String, lumen::action::scripts::Source)> {
    lumen::action::scripts::export_paths(&lumen::action::scripts::tree(swf))
}

fn print_tree(nodes: &[Node], depth: usize) {
    for n in nodes {
        let path = n.path.as_deref().map(|p| format!("  [{p}]")).unwrap_or_default();
        println!("{}{}{}", "  ".repeat(depth), n.label, path);
        print_tree(&n.children, depth + 1);
    }
}

fn tag_at<'a>(swf: &'a Swf, path: &str) -> Result<&'a lumen::Tag> {
    let p = tree::parse_path(path).ok_or_else(|| anyhow!("bad tag path '{path}'"))?;
    swf.tag(&p).ok_or_else(|| anyhow!("no tag at '{path}'"))
}

/// The AS3 method of `name` labelled `label`, with its ABC tag and script index.
fn as3_method(swf: &Swf, name: &str, label: &str) -> Result<(Vec<usize>, lumen::abc::Abc, usize, lumen::abc::scripts::MethodRef)> {
    use lumen::abc::scripts::{entries, methods};
    for (path, abc) in abcs(swf) {
        let Some(e) = entries(&abc).into_iter().find(|e| e.full_name() == name) else { continue };
        let all = methods(&abc, &e);
        return match all.iter().find(|m| m.label == label) {
            Some(m) => Ok((path, abc, e.script, m.clone())),
            None => Err(anyhow!("{name} has no method '{label}'; it has: {}", all.iter().map(|m| m.label.as_str()).collect::<Vec<_>>().join(", "))),
        };
    }
    Err(anyhow!("no AS3 script named '{name}'"))
}

/// One `replace` pair: `data` put in place of the character, tag or script `target`.
fn replace_one(swf: &mut Swf, target: &str, data: &Path, method: Option<&str>, raw: bool, chars: Option<&str>, deobfuscate: bool) -> Result<()> {
    let bytes = std::fs::read(data).with_context(|| format!("reading {}", data.display()))?;
    let text = || String::from_utf8_lossy(&bytes).into_owned();
    if raw {
        let p = tree::parse_path(target).ok_or_else(|| anyhow!("bad tag path '{target}'"))?;
        swf.set_tag_body(&p, bytes)?;
    } else if let Ok(id) = target.parse::<u16>() {
        let p = swf.find_character(id).ok_or_else(|| anyhow!("no character {id}"))?;
        match chars {
            Some(c) => {
                lumen::importers::font(swf, &p, &bytes, &c.chars().collect::<Vec<_>>())?;
            }
            None => lumen::importers::import(swf, &p, &bytes)?,
        }
    } else if let Some(label) = method {
        let (path, mut abc, _, m) = as3_method(swf, target, label)?;
        lumen::abc::asm::assemble_method(&mut abc, m.method, m.owner, &text())?;
        swf.set_abc(&path, &abc)?;
    } else if let Some((_, src)) = as2_scripts(swf).into_iter().find(|(n, _)| *n == target) {
        if data.extension().is_some_and(|e| e.eq_ignore_ascii_case("pcode")) {
            let list = lumen::action::asm::parse_pcode(&text(), swf.header.version)?;
            src.set_actions(swf, &list)?;
        } else {
            use lumen::action::compile::{compile, swf_classes, Target};
            use lumen::action::scripts::Kind;
            let target = match src.kind {
                Kind::ButtonCond => Target::ButtonCond,
                Kind::ClipAction => Target::ClipAction,
                _ => Target::Actions,
            };
            let c = compile(&text(), swf.header.version, target, &swf_classes(swf), Some(&*swf))?;
            src.set_compiled(swf, &c)?;
        }
    } else if let Some((path, id)) = abcs(swf).iter().find_map(|(p, a)| lumen::abc::scripts::entries(a).into_iter().find(|e| e.full_name() == target).map(|e| (p.clone(), e.id()))) {
        let dir = data.parent().map(Path::to_path_buf).unwrap_or_default();
        let include = |name: &str| std::fs::read(dir.join(name)).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
        lumen::edit::set_script_source_with_cfg(swf, &path, &id, &text(), &include, deobfuscate).map_err(|e| anyhow!("line {}: {}", e.line, e.message))?;
    } else {
        return Err(anyhow!("no character or script '{target}'"));
    }
    Ok(())
}

fn save(swf: &Swf, out: &PathBuf) -> Result<()> {
    let opts = SaveOptions { compression: swf.header.compression, encrypt: swf.header.encrypted };
    write_swf(out, swf.save(&opts)?)
}

/// SWF bytes under an `.iggy` name would replace an Iggy movie with a file its game cannot read.
fn write_swf(out: &Path, data: Vec<u8>) -> Result<()> {
    if out.extension().is_some_and(|e| e.eq_ignore_ascii_case("iggy")) {
        return Err(anyhow!("{} would be a SWF: write a .swf, then convert it with swf2iggy", out.display()));
    }
    std::fs::write(out, data).with_context(|| format!("writing {}", out.display()))
}

/// `CON`, `NUL`, `COM1` and the like, with or without an extension; `c` is already uppercased.
fn is_reserved_windows_name(c: &str) -> bool {
    let stem = c.split('.').next().unwrap_or_default().trim_end();
    let port = |p: &str| stem.strip_prefix(p).is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"));
    matches!(stem, "CON" | "PRN" | "AUX" | "NUL") || port("COM") || port("LPT")
}

/// Parses and validates a batch manifest: every non-empty line not starting with `#` is `input[\toutput-key]`, the
/// input relative to the manifest's directory (absolute paths pass through) and the key a
/// relative directory under the output root (default: the input's file stem). Empty fields,
/// unsafe keys, duplicate targets and nested keys are rejected with their line number before
/// scheduling.
fn parse_batch_manifest(manifest: &Path) -> Result<Vec<lumen::export::batch::BatchInput>> {
    let text = std::fs::read_to_string(manifest).with_context(|| format!("reading {}", manifest.display()))?;
    // An editor on Windows may save the manifest with a UTF-8 BOM. It is not part of the first
    // line's input, and dropping it before `lines` keeps every line number as written.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text.as_str());
    let dir = manifest.parent().unwrap_or(Path::new("."));
    let mut inputs = Vec::new();
    // (normalized components, line, key) of the accepted keys, for duplicate and nesting checks.
    let mut accepted: Vec<(Vec<String>, usize, String)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = |msg: String| anyhow!("manifest line {}: {msg}", n + 1);
        let mut fields = line.split('\t');
        let (input, key) = (fields.next().unwrap_or_default().trim(), fields.next().unwrap_or_default().trim());
        if fields.next().is_some() {
            return Err(bad("expected at most two tab-separated fields".into()));
        }
        if input.is_empty() {
            return Err(bad("empty input path".into()));
        }
        let input = dir.join(input);
        let key = if key.is_empty() {
            input.file_stem().and_then(|s| s.to_str()).ok_or_else(|| bad(format!("input '{}' has no file stem", input.display())))?.to_string()
        } else {
            key.to_string()
        };
        // Only plain components are accepted: `..`, `.`, absolute and drive-relative keys
        // (`C:foo`) could escape or alias the output root.
        let comps: Vec<String> = Path::new(&key)
            .components()
            .map(|c| match c {
                std::path::Component::Normal(s) => Ok(s.to_string_lossy().into_owned()),
                _ => Err(format!("output key '{key}' must be a relative path of plain components")),
            })
            .collect::<Result<_, _>>()
            .map_err(bad)?;
        if comps.is_empty() {
            return Err(bad(format!("output key '{key}' is empty")));
        }
        // Normalize keys case-insensitively, with trailing dots and spaces stripped, on every
        // platform: a manifest is a portable artifact, so the same keys must be accepted or rejected
        // identically on Windows, macOS (APFS) and a case-sensitive Linux file system, and two keys
        // must never race for the same physical directory.
        let comps = comps.into_iter().map(|c| lumen::export::fold_case(c.trim_end_matches(['.', ' ']))).collect::<Vec<_>>();
        if comps.iter().any(|c| c.is_empty()) {
            return Err(bad(format!("output key '{key}' has a component that is empty after normalization")));
        }
        if let Some(c) = comps.iter().find(|c| is_reserved_windows_name(c)) {
            return Err(bad(format!("output key '{key}' uses the reserved Windows name '{c}'")));
        }
        // The scripts folder of a key is where its export writes; two keys conflict when one
        // scripts folder contains the other, while plain siblings stay allowed.
        let mut script_path = comps.clone();
        script_path.push(lumen::export::fold_case("scripts"));
        if let Some(prev) = accepted.iter().find(|(c, _, _)| *c == script_path) {
            return Err(bad(format!("duplicate output key '{key}' (line {})", prev.1)));
        }
        if let Some((_, prev, other)) = accepted.iter().find(|(c, _, _)| {
            let (long, short) = if script_path.len() >= c.len() { (&script_path[..], &c[..]) } else { (&c[..], &script_path[..]) };
            long.starts_with(short)
        }) {
            return Err(bad(format!("output key '{key}' overlaps output key '{other}' (line {prev})")));
        }
        accepted.push((script_path, n + 1, key.clone()));
        inputs.push(lumen::export::batch::BatchInput { input, key });
    }
    if inputs.is_empty() {
        return Err(anyhow!("the manifest has no entries"));
    }
    Ok(inputs)
}

#[derive(clap::Args)]
struct DiffArgs {
    /// Older SWF to use as the comparison baseline
    old: PathBuf,
    /// Newer SWF to compare against OLD
    new: PathBuf,
    /// Comma-separated categories to compare: header, swf, bindings, abc, binaryData, images,
    /// sounds, fonts, texts, movies, shapes, morphshapes, frames, sprites, buttons, scripts
    /// (default: all)
    #[arg(long, value_delimiter = ',')]
    kinds: Vec<String>,
    /// Restrict reported script FQNs and asset keys. A plain pattern is a prefix; `*` matches
    /// any run of characters and `?` matches one character (examples: `com.example.*`,
    /// `com.example.ui.?elp`, `images/Logo*`). The filter never hides incomplete diagnostics
    #[arg(long, value_name = "PATTERN")]
    filter: Option<String>,
    /// Script comparison mode: `auto` decompiles healthy ActionScript and falls back to
    /// normalized p-code; `as` renders ActionScript only without fallback; `pcode` compares raw
    /// p-code verbatim and skips decompilation. This affects script bodies/views only
    #[arg(long, value_enum, default_value_t = ScriptModeChoice::Auto)]
    mode: ScriptModeChoice,
    /// Context lines around each changed hunk (unified, git and json; ignored by stat)
    #[arg(short = 'U', long, default_value_t = 3)]
    context: usize,
    /// Representative entries per semantic summary group (0 shows all; ignored by git)
    #[arg(long, default_value_t = lumen::diff::DEFAULT_SUMMARY_LIMIT)]
    summary_limit: usize,
    /// Output format: `unified` (stat header plus line hunks), `stat` (summary and capped
    /// semantic overview without hunks), `json` (complete machine-readable report), or `git`
    /// (viewer-readable virtual `.diff` projection; not `git apply` compatible)
    #[arg(long, value_enum, default_value = "unified")]
    format: DiffFormat,
    /// Export `<stem>.old.png` and `<stem>.new.png` under DIR for changed images. Only `git`
    /// output references written paths; other formats write PNGs without paths. Skipped with
    /// a warning when `--kinds` excludes images
    #[arg(long, value_name = "DIR")]
    export_visuals: Option<PathBuf>,
    /// Write the report to this regular file instead of stdout; a temporary file in the same
    /// directory is replaced into place only after the report is complete
    #[arg(short, long, value_name = "FILE")]
    out: Option<PathBuf>,
    /// Number of large-stack worker threads (default: available cores, capped at 8; 0 is
    /// rejected)
    #[arg(long)]
    threads: Option<usize>,
    /// Return 0 for identical, 1 for differences, or 2 for errors. With this flag an
    /// incomplete comparison also returns 2 after writing the report
    #[arg(long)]
    exit_code: bool,
}

/// The script comparison tier, one-to-one with [`lumen::diff::ScriptMode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ScriptModeChoice {
    Auto,
    As,
    Pcode,
}

impl ScriptModeChoice {
    fn into_mode(self) -> ScriptMode {
        match self {
            Self::Auto => ScriptMode::Auto,
            Self::As => ScriptMode::As,
            Self::Pcode => ScriptMode::Pcode,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum DiffFormat {
    Unified,
    Git,
    Stat,
    Json,
}

fn run_diff(args: DiffArgs, deobfuscate: bool) -> Result<bool> {
    if args.threads == Some(0) {
        return Err(anyhow!("threads must be greater than zero"));
    }
    let kinds: Vec<DiffKind> = args
        .kinds
        .iter()
        .map(|k| DiffKind::parse(k).ok_or_else(|| anyhow!("unknown diff kind '{k}'; valid kinds are {}", DiffKind::canonical_names().join(", "))))
        .collect::<Result<_>>()?;
    let images_enabled = kinds.is_empty()
        || kinds.contains(&DiffKind::Export(lumen::export::Kind::Images));
    validate_diff_destinations(
        args.out.as_deref(),
        args.export_visuals.as_deref().filter(|_| images_enabled),
    )?;
    // Fail fast on an output path that already looks like an input, before either input is
    // read or parsed. Canonical paths catch case variants and junctions; on Unix the path
    // metadata (dev, ino) also catches hard links here, cheaply and without opening the
    // output. The opened-handle re-verification in `open_output` closes the window this
    // early path check leaves (a path swapped in between the two) and is what decides on
    // Windows hard links.
    if let Some(out) = &args.out {
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let path_alias = [&args.old, &args.new]
            .into_iter()
            .any(|input| canon(out) == canon(input) || same_path_file(out, input));
        if path_alias {
            return Err(anyhow!("output '{}' is the same file as an input; refusing to overwrite it", out.display()));
        }
    }
    let opts = DiffOptions {
        kinds: kinds.into_iter().collect(),
        // One three-tier mode: auto/as are semantic with AST gating, pcode is raw verbatim.
        script_mode: args.mode.into_mode(),
        deobfuscate,
        filter: args.filter.filter(|pattern| !pattern.is_empty()),
        context_lines: args.context,
        // `stat` omits line hunks; it still prints summary counts and the capped overview.
        include_hunks: matches!(args.format, DiffFormat::Unified | DiffFormat::Json | DiffFormat::Git),
        ..DiffOptions::default()
    };
    if args.export_visuals.is_some() && !images_enabled {
        eprintln!("warning: --export-visuals skipped because --kinds excludes images");
    }
    // Only a run that will actually write PNGs keeps the parsed models alive; every other
    // run releases them before the report is written.
    let export_visuals_dir = args.export_visuals.filter(|_| images_enabled);
    let old = Input::open(&args.old)?;
    let new = Input::open(&args.new)?;
    // Only the open handles stay alive after parsing, except when `--export-visuals` asks
    // for the decoded image tags again: then the parsed models live until the export is
    // written. The report owns no bytes from either model.
    //
    // An omitted `--threads` means "use the machine": the interpreter diff is the expensive
    // part of a run, and serial default behavior left every core idle. `--threads 1` stays
    // strictly single-threaded, and the parsed models are still released right below.
    let threads = args.threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |count| count.get().min(8)));
    let (old_swf, new_swf) = if threads > 1 {
        std::thread::scope(|s| {
            let old_handle = s.spawn(|| old.parse());
            let new_res = new.parse();
            let old_res = old_handle.join().expect("parse thread panicked");
            (old_res, new_res)
        })
    } else {
        (old.parse(), new.parse())
    };
    let (old_swf, new_swf) = (old_swf?, new_swf?);
    // Always use a reusable `BigStackPool` (even for `--threads 1`) so serial runs never spawn
    // a fresh 1 GiB thread per pack and thread-pool creation failures return exit code 2 cleanly.
    let pool = lumen::abc::decomp::BigStackPool::new(threads, 32 << 20)
        .context("creating worker thread pool")?;
    let report = if threads > 1 {
        diff::diff_swfs_with_pool(&pool, &old_swf, &new_swf, &opts)?
    } else {
        pool.install(|| diff::diff_swfs(&old_swf, &new_swf, &opts))?
    };
    // Keep the bounded pool alive across visual PNG export so `--threads` governs multi-image
    // encoding too (avoiding Rayon's global thread pool).
    let exported = match &export_visuals_dir {
        Some(dir) => export_visuals(
            dir,
            args.out.as_deref(),
            &[&old, &new],
            &old_swf,
            &new_swf,
            &report,
            &pool,
        )?,
        None => ExportedVisuals::default(),
    };
    drop(pool);
    drop((old_swf, new_swf));
    // The output is always plain text — no ANSI escapes on any path — so a pipe, a file, or
    // a diff tool reading this command gets exactly the same bytes. The labels are the real
    // input paths, which is what makes the closing hint copy-pasteable.
    let visuals_dir = export_visuals_dir
        .as_ref()
        .map(|dir| {
            dir.to_str().map(str::to_owned).ok_or_else(|| {
                anyhow!(
                    "export visuals path '{}' is not valid UTF-8 and cannot be represented accurately in diff output",
                    dir.display()
                )
            })
        })
        .transpose()?;
    // A non-UTF-8 input path cannot be written losslessly into a copy-pasteable shell command:
    // `display()` would substitute U+FFFD and point at a file that does not exist. An empty
    // label tells the renderer to suppress inspect hints instead of emitting an unusable command.
    let path_label = |path: &Path| -> String {
        path.to_str().map(str::to_owned).unwrap_or_default()
    };
    let render = diff::RenderOptions {
        summary_limit: args.summary_limit,
        visuals_dir,
        visual_stems: exported.stems,
        old_label: Some(path_label(&args.old)),
        new_label: Some(path_label(&args.new)),
    };
    let write_report = |out: &mut dyn Write| {
        match args.format {
            DiffFormat::Unified => diff::write_unified(&report, out, &render)?,
            DiffFormat::Git => diff::write_git(&report, out, &render)?,
            DiffFormat::Stat => diff::write_stat(&report, out, &render)?,
            DiffFormat::Json => diff::write_json(&report, out, &render)?,
        }
        out.flush()
    };
    if let Some(path) = args.out {
        let mut out = open_output(&path, &[&old, &new], &exported.written)?;
        write_report(&mut out).with_context(|| format!("writing {}", path.display()))?;
        commit_output(out, &[&old, &new], &exported.written)?;
    } else {
        write_report(&mut io::BufWriter::new(io::stdout().lock())).context("writing diff to stdout")?;
    }
    // A closed downstream pipe (for example `diff ... | head`) ends the stream; the
    // comparison itself succeeded and the partial report is expected.
    // An incomplete verdict is an error for a caller that asked for a machine-readable one:
    // the raw-byte comparison of an unindexable ABC or untraversable sprite cannot prove
    // "identical". Return normally through `main` so pool, file and process resources drop.
    if !report.is_complete() && args.exit_code {
        return Err(anyhow!(
            "{} incomplete comparison(s); the diff verdict is not exhaustive",
            report.incomplete.len()
        ));
    }
    Ok(report.has_differences())
}

fn is_broken_pipe(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|io_err| io_err.kind() == io::ErrorKind::BrokenPipe)
    })
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Diff(args) => {
            let exit_code = args.exit_code;
            match run_diff(args, cli.deobfuscate) {
                Ok(changed) if exit_code && changed => std::process::exit(1),
                Ok(_) => return Ok(()),
                Err(err) if is_broken_pipe(&err) => std::process::exit(0),
                Err(err) if exit_code => {
                    eprintln!("Error: {err:#}");
                    std::process::exit(2);
                }
                Err(err) => return Err(err),
            }
        }
        Cmd::Mxmlc { args } => {
            let (opts, output, configs) = mxmlc_options(&args)?;
            for c in &configs {
                let shown = std::fs::canonicalize(c).unwrap_or(c.clone());
                println!("Loading configuration file {}", shown.display().to_string().trim_start_matches(r"\\?\"));
            }
            let print = |d: &lumen::asc::flex2::Diagnostic| {
                if d.level == lumen::asc::flex2::Level::Info {
                    println!("{}", d.text);
                } else {
                    eprintln!("{}", d.text);
                }
            };
            let errors = match lumen::asc::flex2::compile_application(&opts) {
                Ok(app) => {
                    for d in &app.diagnostics {
                        print(d);
                    }
                    let shown = |p: &PathBuf| std::fs::canonicalize(p).unwrap_or(p.clone()).display().to_string().trim_start_matches(r"\\?\").to_string();
                    if app.up_to_date {
                        println!("{} is up-to-date and does not have to be rebuilt.", shown(&output));
                    } else {
                        std::fs::write(&output, &app.swf).with_context(|| format!("writing {}", output.display()))?;
                        if let (Some(cache), Some(out)) = (&app.cache, &opts.output) {
                            std::fs::write(format!("{}.cache", out.display()), cache).with_context(|| format!("writing {}.cache", out.display()))?;
                        }
                        println!("{} ({} bytes)", shown(&output), app.swf.len());
                    }
                    0
                }
                Err(diagnostics) => {
                    for d in &diagnostics {
                        print(d);
                    }
                    diagnostics.iter().filter(|d| d.level == lumen::asc::flex2::Level::Error).count().max(1)
                }
            };
            if errors > 0 {
                std::process::exit(errors as i32);
            }
        }
        Cmd::Deobfuscate { input, output, dead_code, group_parts } => {
            use lumen::edit::Deobfuscation as D;
            let level = if dead_code {
                D::DeadCode
            } else if group_parts {
                D::GroupParts
            } else {
                D::Traps
            };
            let mut swf = open(&input)?;
            let n = lumen::edit::deobfuscate(&mut swf, level).map_err(|e| anyhow!(e))?;
            save(&swf, &output)?;
            println!("{n} methods deobfuscated");
        }
        Cmd::Info { file } => {
            let swf = open(&file)?;
            let h = &swf.header;
            println!("Signature:   {}", h.signature);
            println!("Compression: {:?}{}", h.compression, if h.encrypted { " (Harman encrypted)" } else { "" });
            println!("Version:     {}", h.version);
            println!("File size:   {}", h.file_size);
            println!("Frame size:  {} x {} px", swf.frame_rect.width_px(), swf.frame_rect.height_px());
            println!("Frame rate:  {}", swf.frame_rate);
            println!("Frames:      {}", swf.frame_count);
            println!("Tags:        {}", swf.timeline.tags.len());
            println!("ActionScript {}", if swf.is_as3() { "3" } else { "1/2" });
            for w in &swf.warnings {
                println!("Warning:     {w}");
            }
        }
        Cmd::Tags { file, raw } => {
            let swf = open(&file)?;
            print_tree(&if raw { tree::tag_list(&swf) } else { tree::resource_tree(&swf) }, 0);
        }
        Cmd::Tag { file, path } => {
            let swf = open(&file)?;
            for f in lumen::info::describe(tag_at(&swf, &path)?) {
                println!("{}: {}", f.name, f.value);
            }
        }
        Cmd::ExtractTag { file, path, out } => {
            let swf = open(&file)?;
            std::fs::write(&out, &tag_at(&swf, &path)?.body)?;
        }
        Cmd::Export { file, outdir, kinds, png, wav, shapes_png, frames_svg, texts_svg, zoom, pcode, select_class } => {
            let swf = open(&file)?;
            let mut kinds: Vec<Kind> = if kinds.is_empty() {
                if select_class.is_empty() { Kind::ALL.to_vec() } else { vec![Kind::Scripts] }
            } else {
                kinds.iter().map(|k| Kind::parse(k).ok_or_else(|| anyhow!("unknown kind '{k}'"))).collect::<Result<_>>()?
            };
            let selected = !select_class.is_empty() && kinds.contains(&Kind::Scripts);
            if selected {
                kinds.retain(|&k| k != Kind::Scripts);
            }
            let opts = Options { png_only: png, wav_only: wav, shapes_png, frames_svg, texts_svg, zoom, scripts_pcode: pcode };
            let exporter = Exporter::with_deobfuscate(&swf, cli.deobfuscate);
            let (written, mut errors) = if kinds.is_empty() { (Vec::new(), Vec::new()) } else { exporter.write_all(&outdir, &kinds, opts) };
            let mut count = written.len();
            if selected {
                let (n, e) = exporter.write_as3_selected(&outdir, pcode, |name| select_class.iter().any(|p| lumen::abc::scripts::class_matches(p, name)));
                count += n;
                errors.extend(e);
            }
            println!("{count} files written to {}", outdir.display());
            for e in &errors {
                eprintln!("error: {e}");
            }
        }
        Cmd::ExportBatch { manifest, output_root, threads } => {
            let inputs = parse_batch_manifest(&manifest)?;
            let pool = lumen::abc::decomp::BigStackPool::new(threads.max(1), 32 << 20)?;
            let stats = lumen::export::batch::batch(&pool, &inputs, &output_root, cli.deobfuscate);
            println!("prescan {:.1?}, export {:.1?}, wall {:.1?}", stats.prescan, stats.export, stats.wall);
            let mut failed = 0;
            for (input, r) in inputs.iter().zip(&stats.results) {
                match &r.outcome {
                    Ok(o) => {
                        for e in &o.errors {
                            eprintln!("error: {}: {e}", input.input.display());
                        }
                        failed += usize::from(!o.errors.is_empty());
                    }
                    Err(e) => {
                        eprintln!("error: {e}");
                        failed += 1;
                    }
                }
            }
            let files: usize = stats.results.iter().map(|r| r.outcome.as_ref().ok().map_or(0, |o| o.files)).sum();
            println!("{} of {} inputs exported, {} files", inputs.len() - failed, inputs.len(), files);
            if failed > 0 {
                return Err(anyhow!("{failed} inputs failed"));
            }
        }
        Cmd::Render { file, what, out, zoom } => {
            let swf = open(&file)?;
            let r = lumen::render::Renderer::new(&swf);
            let svg = match what.strip_prefix("frame:") {
                Some(n) => r.frame_svg(n.parse::<usize>()?.saturating_sub(1)),
                None => {
                    let id: u16 = what.parse()?;
                    match r.character(id) {
                        Some(t) if lumen::morph::is_morph(t.code) && out.extension().is_some_and(|e| e == "svg") => r.morph_svg(id)?,
                        _ => r.character_svg(id, 0, lumen::render::display::BUTTON_UP)?,
                    }
                }
            };
            if out.extension().is_some_and(|e| e.eq_ignore_ascii_case("png")) {
                std::fs::write(&out, lumen::render::raster::png(&svg, zoom)?)?;
            } else {
                std::fs::write(&out, svg)?;
            }
        }
        Cmd::Frame { file, frame } => {
            let swf = open(&file)?;
            let list = lumen::render::display::display_list(&swf.timeline.tags, frame.saturating_sub(1));
            for p in list.values() {
                let m = &p.matrix;
                println!(
                    "depth {:>4}  char {:>5}  since {:>3}  ratio {:>5}  clip {:>4}  matrix [{:.3} {:.3} {:.3} {:.3} {} {}]{}",
                    p.depth, p.id, p.since + 1, p.ratio, p.clip_depth, m.a, m.b, m.c, m.d, m.tx, m.ty,
                    p.name.as_deref().map(|n| format!("  name {n}")).unwrap_or_default()
                );
            }
        }
        Cmd::Scripts { file } => {
            let swf = open(&file)?;
            for (_, abc) in abcs(&swf) {
                for e in lumen::abc::scripts::entries(&abc) {
                    println!("{:<10} {}", e.kind, e.full_name());
                }
            }
            for (name, _) in as2_scripts(&swf) {
                println!("{:<10} {name}", "as2");
            }
        }
        Cmd::Pcode { file, name, method: Some(label) } => {
            let swf = open(&file)?;
            let (_, mut abc, script, m) = as3_method(&swf, &name, &label)?;
            if cli.deobfuscate {
                lumen::abc::decomp::deobf::remove_traps_script(&mut abc, script);
            }
            print!("{}", m.pcode(&abc));
        }
        Cmd::Pcode { file, name, method: None } => {
            let swf = open(&file)?;
            let mut found = false;
            for (_, abc) in abcs(&swf) {
                for e in lumen::abc::scripts::entries(&abc) {
                    if e.full_name() == name {
                        print!("{}", lumen::abc::scripts::entry_pcode_with(&abc, &e, cli.deobfuscate));
                        found = true;
                    }
                }
            }
            for (n, src) in as2_scripts(&swf) {
                if n == name {
                    print!("{}", lumen::action::pcode::to_pcode(&src.actions_with(&swf, cli.deobfuscate)));
                    found = true;
                }
            }
            if !found {
                return Err(anyhow!("no script named '{name}'"));
            }
        }
        Cmd::As3 { file, name } => {
            let swf = open(&file)?;
            let all = abcs(&swf);
            let refs: Vec<&lumen::abc::Abc> = all.iter().map(|(_, a)| a).collect();
            let index = lumen::abc::decomp::index_for(&refs);
            let ctx = lumen::abc::decomp::SwfContext::of(&swf);
            let cfg = lumen::abc::decomp::ctx::Config { deobfuscate: cli.deobfuscate, ..Default::default() };
            let mut found = false;
            for (_, abc) in &all {
                for e in lumen::abc::scripts::entries(abc) {
                    if e.full_name() == name {
                        print!("{}", lumen::abc::decomp::entry_source_with(&index, abc, &e, &ctx, cfg.clone()));
                        found = true;
                    }
                }
            }
            if !found {
                return Err(anyhow!("no script named '{name}'"));
            }
        }
        Cmd::As2 { file, name } => {
            let swf = open(&file)?;
            let src = as2_scripts(&swf).into_iter().find(|(n, _)| *n == name).map(|(_, s)| s).ok_or_else(|| anyhow!("no script named '{name}'"))?;
            print!("{}", Exporter::with_deobfuscate(&swf, cli.deobfuscate).as2_source(&src));
        }
        Cmd::Replace { input, output, pairs, method, raw, chars } => {
            if pairs.len() % 2 != 0 {
                return Err(anyhow!("replace takes TARGET DATA pairs, but '{}' has no DATA", pairs[pairs.len() - 1]));
            }
            if pairs.len() > 2 && (method.is_some() || chars.is_some()) {
                return Err(anyhow!("--method and --chars take a single TARGET DATA pair"));
            }
            let mut swf = open(&input)?;
            for pair in pairs.chunks(2) {
                let (target, data) = (&pair[0], Path::new(&pair[1]));
                replace_one(&mut swf, target, data, method.as_deref(), raw, chars.as_deref(), cli.deobfuscate).with_context(|| format!("replacing {target}"))?;
            }
            save(&swf, &output)?;
        }
        Cmd::AddScript { input, output, name, source, tag } => {
            let mut swf = open(&input)?;
            let bytes = std::fs::read(&source).with_context(|| format!("reading {}", source.display()))?;
            let tag = tag.map(|t| tree::parse_path(&t).ok_or_else(|| anyhow!("bad tag path '{t}'"))).transpose()?;
            lumen::edit::add_as3_script(&mut swf, tag.as_deref(), &name, &String::from_utf8_lossy(&bytes)).map_err(|e| anyhow!("line {}: {}", e.line, e.message))?;
            save(&swf, &output)?;
        }
        Cmd::Bundle { file, outdir } => {
            let data = std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
            let b = lumen::bundle::open(&file, &data)?;
            for (key, bytes) in &b.entries {
                println!("{key}  {} bytes", bytes.len());
                if let Some(dir) = &outdir {
                    let rel: PathBuf = Path::new(key.trim_matches(['[', ']'])).components().filter(|c| matches!(c, std::path::Component::Normal(_))).collect();
                    let out = dir.join(rel);
                    let out = if out.extension().is_none() { out.with_extension("swf") } else { out };
                    if let Some(p) = out.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    std::fs::write(&out, bytes).with_context(|| format!("writing {}", out.display()))?;
                }
            }
        }
        Cmd::Swc { input, output, no_deps } => {
            std::fs::write(&output, lumen::export::swc::swc(&open(&input)?, no_deps)?)?;
        }
        Cmd::Xfl { input, output, version, compressed, no_scripts } => {
            let swf = open(&input)?;
            let version = match version {
                Some(v) => lumen::xfl::FlaVersion::parse(&v).ok_or_else(|| anyhow!("unknown FLA version {v}"))?,
                None if swf.is_as3() => lumen::xfl::FlaVersion::Cc,
                None => lumen::xfl::FlaVersion::Cs6,
            };
            let mtime = std::fs::metadata(&input).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64);
            let opts = lumen::xfl::Options { compressed, version, export_script: !no_scripts, deobfuscate: cli.deobfuscate, timestamp: mtime, ..Default::default() };
            let base = output.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "movie".into());
            let dir = output.parent().map(Path::to_path_buf).unwrap_or_default();
            let out = lumen::xfl::convert(&swf, &base, &opts)?;
            lumen::xfl::convert::write(&out, &dir, &base, compressed)?;
        }
        Cmd::Swf2iggy { input, output, variant } => {
            let variant = lumen::iggy::file::Variant::parse(&variant)?;
            let name = input.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "movie.swf".into());
            let (mut file, warnings) = lumen::iggy::from_swf::create(&open(&input)?, variant, &name)?;
            for w in warnings {
                eprintln!("Warning: {w}");
            }
            std::fs::write(&output, file.save()?)?;
        }
        Cmd::Iggy2swf { input, output } => {
            let data = std::fs::read(&input).with_context(|| format!("reading {}", input.display()))?;
            let name = input.file_name().map(|n| n.to_string_lossy().into_owned());
            let file = lumen::iggy::file::IggyFile::read(&data, name.as_deref())?;
            std::fs::write(&output, lumen::iggy::to_swf::swf_bytes(&file)?)?;
        }
        Cmd::Sol { file, set, out } => {
            let mut sol = lumen::amf::Sol::parse(&std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?)?;
            match (set, out) {
                (Some(text), Some(out)) => {
                    sol.set_text(&std::fs::read_to_string(&text)?).map_err(|e| anyhow!("{e}"))?;
                    std::fs::write(&out, sol.write()?)?;
                }
                _ => println!("{}", sol.to_text()),
            }
        }
        Cmd::Amf { file } => {
            let (amf, v) = lumen::amf::read_amf3(&std::fs::read(&file)?)?;
            println!("{}", lumen::amf::to_text(&amf, &v));
        }
        Cmd::Decompress { input, output } => {
            write_swf(&output, open(&input)?.uncompressed_bytes()?)?;
        }
        Cmd::Compress { input, output, format, encrypt } => {
            let compression = Compression::parse(&format).ok_or_else(|| anyhow!("unknown format '{format}'"))?;
            write_swf(&output, open(&input)?.save(&SaveOptions { compression, encrypt })?)?;
        }
    }
    Ok(())
}

#[cfg(test)]
use lumen::diff::visual_stem;

#[cfg(test)]
mod visual_stem_tests {
    use std::collections::BTreeSet;

    use super::{is_reserved_windows_name, unique_visual_stem, visual_stem};

    #[test]
    fn validate_diff_destinations_rejects_empty_paths() {
        let empty = std::path::Path::new("");
        let err = super::validate_diff_destinations(Some(empty), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("output path must not be empty"), "{err}");

        let err = super::validate_diff_destinations(None, Some(empty))
            .unwrap_err()
            .to_string();
        assert!(err.contains("export visuals path must not be empty"), "{err}");
    }

    #[test]
    fn output_handle_rejects_an_already_written_visual_before_truncation() {
        use std::fs;
        let dir = std::env::temp_dir().join(format!("lumen-output-handle-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let image = dir.join("image.png");
        let report = dir.join("report.txt");
        fs::write(&image, b"preserve").unwrap();
        fs::hard_link(&image, &report).unwrap();
        let result = super::open_output(
            &report,
            &[],
            &[(super::path_identity(&image).unwrap(), image.clone())].into(),
        );
        assert!(result.unwrap_err().to_string().contains("conflicts with visual"));
        assert_eq!(fs::read(&image).unwrap(), b"preserve");
        fs::remove_file(report).unwrap();
        fs::remove_file(image).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn uncommitted_staged_output_preserves_existing_content_and_cleans_temp() {
        use std::fs;
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("lumen-staged-output-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let input = dir.join("input.swf");
        let report = dir.join("report.txt");
        fs::write(&input, b"input").unwrap();
        fs::write(&report, b"preserve").unwrap();
        let input = super::Input::open(&input).unwrap();
        {
            let mut staged = super::open_output(&report, &[&input], &Default::default()).unwrap();
            staged.write_all(b"partial").unwrap();
            assert_eq!(fs::read(&report).unwrap(), b"preserve");
        }
        assert_eq!(fs::read(&report).unwrap(), b"preserve");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary output left behind: {leftovers:?}");
        fs::remove_file(&report).unwrap();
        fs::remove_file(&input.path).unwrap();
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn failed_commit_rechecks_destination_and_cleans_temp() {
        use std::fs;
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("lumen-staged-commit-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let input_path = dir.join("input.swf");
        let report = dir.join("report.txt");
        fs::write(&input_path, b"original input").unwrap();
        fs::write(&report, b"old report").unwrap();
        let input = super::Input::open(&input_path).unwrap();
        let mut staged = super::open_output(&report, &[&input], &Default::default()).unwrap();
        staged.write_all(b"replacement").unwrap();
        // Swap the destination to an input hard link while the staged bytes are buffered.
        fs::remove_file(&report).unwrap();
        let linked = fs::hard_link(&input_path, &report);
        match linked {
            Ok(()) => {
                let err = super::commit_output(staged, &[&input], &Default::default()).unwrap_err();
                assert!(err.to_string().contains("same file"), "{err}");
                assert_eq!(fs::read(&input_path).unwrap(), b"original input");
                assert_eq!(fs::read(&report).unwrap(), b"original input");
            }
            Err(err) => {
                drop(staged);
                eprintln!("skipped hard-link commit check: {err}");
            }
        }
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary output left behind: {leftovers:?}");
        let _ = fs::remove_file(&report);
        fs::remove_file(&input_path).unwrap();
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn reserved_characters_fold_to_one_shape() {
        assert_eq!(visual_stem("Assets_0"), "Assets_0");
        assert_eq!(visual_stem("images:149"), "images_149");
        assert_eq!(visual_stem(r#"a/b\c*d?e<f>g|h"i"#), "a_b_c_d_e_f_g_h_i");
    }

    #[test]
    fn control_characters_and_dot_names_never_form_an_unusable_stem() {
        assert_eq!(visual_stem("a\u{0}b\u{7f}c"), "a_b_c");
        assert_eq!(visual_stem(""), "_");
        assert_eq!(visual_stem("."), "_.");
        assert_eq!(visual_stem(".."), "_..");
        // A real key named `_` stays itself; the reserved names are the only special ones.
        assert_eq!(visual_stem("_"), "_");
        assert_eq!(visual_stem("normal"), "normal");
    }

    #[test]
    fn colliding_keys_get_deterministic_distinct_stems() {
        let mut used = BTreeSet::new();
        // `images:2` and `images_2` sanitize to the same base; the second one gets a tail.
        let first = unique_visual_stem("images:2", &mut used);
        let second = unique_visual_stem("images_2", &mut used);
        assert_eq!(first, "images_2");
        assert_eq!(second, "images_2_2");
        // A third collision keeps counting, and a genuinely different key is untouched.
        assert_eq!(unique_visual_stem("images:2", &mut used), "images_2_3");
        assert_eq!(unique_visual_stem("images:3", &mut used), "images_3");

        // Repeating the walk over a fresh set yields the same assignment.
        let mut again = BTreeSet::new();
        assert_eq!(unique_visual_stem("images:2", &mut again), "images_2");
        assert_eq!(unique_visual_stem("images_2", &mut again), "images_2_2");
        assert_eq!(unique_visual_stem("images:2", &mut again), "images_2_3");
    }

    #[test]
    fn stems_are_unique_under_case_folding() {
        let mut used = BTreeSet::new();
        // `Foo` and `foo` are distinct keys but one file on Windows and macOS; the second must
        // not reuse the first's stem, and each keeps the casing it was given.
        let upper = unique_visual_stem("Foo", &mut used);
        let lower = unique_visual_stem("foo", &mut used);
        assert_eq!(upper, "Foo");
        assert_eq!(lower, "foo_2");
        assert_ne!(upper.to_ascii_lowercase(), lower.to_ascii_lowercase());

        // The same holds when the pair collides only after sanitizing, in either order.
        let mut other = BTreeSet::new();
        assert_eq!(unique_visual_stem("Images_2", &mut other), "Images_2");
        assert_eq!(unique_visual_stem("images:2", &mut other), "images_2_2");
        assert_eq!(unique_visual_stem("IMAGES_2", &mut other), "IMAGES_2_3");
    }

    #[test]
    fn windows_device_names_are_escaped_case_insensitively() {
        for key in ["CON", "con", "Nul", "nul", "PRN", "aux", "COM1", "com1", "LPT9", "CON.txt", "CON ", "nul."] {
            let stem = visual_stem(key);
            assert!(stem.starts_with('_'), "{key} -> {stem} was not escaped");
            assert!(!is_reserved_windows_name(&stem.to_ascii_uppercase()), "{key} -> {stem} still collides with a reserved name");
        }
        assert_eq!(visual_stem("CON"), "_CON");
        assert_eq!(visual_stem("con"), "_con");
        assert_eq!(visual_stem("com1"), "_com1");
        // A name that merely contains a device name is not reserved and stays untouched.
        assert_eq!(visual_stem("CONSOLE"), "CONSOLE");
    }

    #[test]
    fn a_tail_that_would_collide_keeps_taking_the_next_free_slot() {
        let mut used = BTreeSet::new();
        // A key literally named `images_2_2` must not let the collision tail reuse its name.
        let taken = unique_visual_stem("images_2_2", &mut used);
        used.insert(taken);
        assert_eq!(unique_visual_stem("images:2", &mut used), "images_2");
        assert_eq!(unique_visual_stem("images_2", &mut used), "images_2_3");
    }

    #[test]
    fn unicode_case_folding_detects_visual_collisions_and_allocates_distinct_stems() {
        let mut used = BTreeSet::new();
        let mut folded_used = BTreeSet::new();
        let upper = super::allocate_cli_visual_stem("Ä", &mut used, &mut folded_used);
        let lower = super::allocate_cli_visual_stem("ä", &mut used, &mut folded_used);
        assert_eq!(upper, "_u00c4_");
        assert_eq!(lower, "_u00e4_");
        assert_ne!(upper.to_lowercase(), lower.to_lowercase());

        let a = std::path::Path::new("vis/Ä.old.png");
        let b = std::path::Path::new("vis/ä.old.png");
        assert!(super::same_visual_name_for_platform(a, b, true, true));
        assert!(super::same_visual_name_for_platform(a, b, true, false));
        assert!(!super::same_visual_name_for_platform(a, b, false, false));
    }

    #[test]
    fn validate_diff_destinations_rejects_non_utf8_export_visuals() {
        #[cfg(unix)]
        let bad = {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            std::path::PathBuf::from(OsStr::from_bytes(b"vis_\xff"))
        };
        #[cfg(windows)]
        let bad = {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;
            std::path::PathBuf::from(OsString::from_wide(&[b'v' as u16, 0xD800]))
        };
        let err = super::validate_diff_destinations(None, Some(&bad))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not valid UTF-8"), "{err}");
    }
}
