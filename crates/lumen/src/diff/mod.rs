//! Compare SWF headers, assets, and scripts and render deterministic plain-text diffs.

#[allow(dead_code)]
mod align;
#[allow(dead_code)]
mod digest;
#[allow(dead_code)]
mod encoder;
#[allow(dead_code)]
mod frame_events;
#[allow(dead_code)]
mod hungarian;
#[allow(dead_code)]
mod lex;
#[allow(dead_code)]
mod line_diff;
#[allow(dead_code)]
mod report;
#[allow(dead_code)]
mod util;

use std::collections::BTreeSet;

use serde::Serialize;

use crate::export::Kind;

pub use report::*;

/// Top-level categories that can be included or filtered in a diff run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub enum DiffKind {
    Header,
    Swf,
    Bindings,
    Abc,
    Export(Kind),
}

#[allow(dead_code)]
impl DiffKind {
    /// Canonical names of every diff category, in display order. This is the single source of
    /// truth for valid `--kinds` values: each name is the only spelling [`Self::parse`]
    /// accepts, and the help text is generated from the same list.
    pub fn canonical_names() -> Vec<&'static str> {
        let mut names = vec!["header", "swf", "bindings", "abc", "binaryData"];
        names.extend(
            Kind::ALL
                .iter()
                .map(|kind| kind.dir())
                .filter(|name| *name != "binaryData"),
        );
        names
    }

    pub fn parse(s: &str) -> Option<Self> {
        const NAMES: [(&str, DiffKind); 4] = [
            ("header", DiffKind::Header),
            ("swf", DiffKind::Swf),
            ("bindings", DiffKind::Bindings),
            ("abc", DiffKind::Abc),
        ];
        let s = s.trim();
        NAMES
            .iter()
            .find(|(name, _)| s.eq_ignore_ascii_case(name))
            .map(|&(_, kind)| kind)
            .or_else(|| {
                Kind::ALL
                    .iter()
                    .find(|kind| kind.dir().eq_ignore_ascii_case(s))
                    .map(|&kind| Self::Export(kind))
            })
    }
}

/// How script bodies are compared and rendered. `ScriptMode` governs scripts only; asset
/// pairing and symbol/export binding identity are computed independently of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[allow(dead_code)]
pub enum ScriptMode {
    /// Semantic. AST-gated `.as` when both bodies are healthy; automatic normalized p-code
    /// fallback when either decompiles degraded or only the normalized p-code disagrees.
    #[default]
    Auto,
    /// Semantic, ActionScript only: no p-code view and no fallback. A degraded method renders
    /// an unavailability placeholder instead.
    As,
    /// Raw p-code verbatim for script bodies: no decompilation, no normalization, no
    /// non-semantic folding. Asset pairing and binding identity are unaffected.
    Pcode,
}

/// The phase a report was produced in, recorded in the `--format json` envelope so a
/// consumer knows whether script verdicts are semantic (AST-gated) or raw p-code verbatim.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[allow(dead_code)]
pub enum ReportMode {
    #[default]
    Semantic,
    Pcode,
}

/// Configuration for comparing two SWFs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffOptions {
    /// Empty set means compare all kinds.
    pub kinds: BTreeSet<DiffKind>,
    pub script_mode: ScriptMode,
    /// Run deobfuscation before indexing and diffing scripts.
    pub deobfuscate: bool,
    /// Retain AST-equivalent changes and pure character-ID shifts. This option controls
    /// ID shifts even when [`ScriptMode::Pcode`] compares script bodies verbatim.
    pub show_non_semantic: bool,
    /// Fuzzy rename threshold in basis points (`0..=10_000`, e.g. `7500` = 75.00%).
    /// `0` disables fuzzy rename matching.
    pub rename_threshold_bps: u16,
    /// Optional prefix/glob filter on script FQN or asset key. An empty string (`Some("")`) is
    /// normalized to `None` so it behaves identically to passing no filter. The filter selects
    /// reported entries; it never hides incomplete diagnostics for corrupt or unconfirmable
    /// ABC containers, which keep the report incomplete (exit 2 under `--exit-code`).
    pub filter: Option<String>,
    /// Unified diff context lines around each hunk (default `3`).
    pub context_lines: usize,
    /// Whether line hunks are computed and retained. Reports that only need verdicts and
    /// counts (`--format stat`) set this to `false`: verdict, `fallback_to_pcode`, and
    /// diagnostic (`warnings`/`incomplete`) accounting stay untouched while `views`/`hunks`
    /// omit line diffs.
    pub include_hunks: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            kinds: BTreeSet::new(),
            script_mode: ScriptMode::Auto,
            deobfuscate: false,
            show_non_semantic: false,
            rename_threshold_bps: 7500,
            filter: None,
            context_lines: 3,
            include_hunks: true,
        }
    }
}

#[allow(dead_code)]
pub fn includes(opts: &DiffOptions, kind: DiffKind) -> bool {
    opts.kinds.is_empty() || opts.kinds.contains(&kind)
}
