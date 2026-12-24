//! Report formatters in [`readable`] and [`git`] share the plain-text helpers and cleanup.

mod common;
mod git;
mod readable;
mod style;
mod text;

pub(super) use git::format_git;
pub(super) use readable::{format_json, format_stat, format_unified};

#[cfg(test)]
mod tests;
