//! Report formatters sharing plain-text helpers and semantic descriptor cleanup.

mod common;
mod readable;
mod style;
mod text;

pub(super) use readable::{format_json, format_stat, format_unified};

#[cfg(test)]
mod tests;
