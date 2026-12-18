//! One module per feature file in `.dogfooding/features/`. Each public
//! function is one scenario; its doc comment names the ID.

pub mod api;
pub mod basecamp;
pub mod build;
pub mod cli;
pub mod create;
pub mod deploy;
pub mod diag;
pub mod localnet;
pub mod run;
pub mod runner;
pub mod skills;
pub mod spel;
pub mod tnode;
pub mod trpc;
pub mod tui;
pub mod wallet;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// The release stack the scenarios name (`.dogfooding/product.md`, "Release
/// stack"). The sync check that plain `cargo test` runs fails when one of
/// these no longer appears in `src/constants.rs` or the default template, so
/// a stack bump cannot leave the suite asserting the old one.
pub mod stack {
    pub const LEZ_TAG: &str = "v0.4.1";
    pub const LEZ_SHA: &str = "347821138182b9daf09b5a8472ef003d959f51b2";
    pub const SPEL_TAG: &str = "v0.8.1";
    pub const SPEL_SHA: &str = "2258072f167dbde78ce0d5566bcc5b06ed8b4675";
    /// The `r0vm` scaffold provisions; the template pins `risc0-zkvm` to it.
    pub const RISC0: &str = "3.1.0";
    /// LEZ's Rust toolchain, which the default template adopts.
    pub const TOOLCHAIN: &str = "1.98.1";
    /// The localnet's genesis-funded dev account `setup` imports.
    pub const DEV_FUNDER: &str = "7VDm7YRPvimbZgCzuFqCGf6RwPsTV3XY5W9DzT71oain";
    /// The one clock account at the default pin.
    pub const CLOCK: &str = "4BdcjoXkq786TMWcBGGHqcxeLYMZmn17rL4eM9ZyRWNT";

    /// `(value, file it must appear in)` for the sync check.
    pub const SOURCES: &[(&str, &str)] = &[
        (LEZ_TAG, "src/constants.rs"),
        (LEZ_SHA, "src/constants.rs"),
        (SPEL_TAG, "src/constants.rs"),
        (SPEL_SHA, "src/constants.rs"),
        (RISC0, "templates/default/Cargo.toml.template"),
        (TOOLCHAIN, "templates/default/rust-toolchain.toml"),
        (DEV_FUNDER, ".dogfooding/features/setup-and-build.md"),
        (CLOCK, ".dogfooding/features/test-node-rpc.md"),
    ];
}

/// The body of a `[section]` of a TOML document: the lines up to the next
/// table header.
pub fn toml_section(text: &str, header: &str) -> String {
    let mut body = String::new();
    let mut inside = false;
    for line in text.lines() {
        if line.trim() == header {
            inside = true;
            continue;
        }
        if inside {
            if line.starts_with('[') {
                break;
            }
            body.push_str(line);
            body.push('\n');
        }
    }
    body
}

/// A `key = "value"` string value inside a TOML section body.
pub fn toml_value(section: &str, key: &str) -> Option<String> {
    section.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
    })
}

/// Relative paths of every file under `root`, skipping directories named in
/// `prune` at the top level.
pub fn files_under(root: &Path, prune: &[&str]) -> BTreeSet<String> {
    fn walk(dir: &Path, root: &Path, prune: &[&str], out: &mut BTreeSet<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            if prune.contains(&rel.as_str()) {
                continue;
            }
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                walk(&path, root, prune, out);
            } else {
                out.insert(rel);
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, root, prune, &mut out);
    out
}

/// Names directly inside `dir` (like `ls -A`).
pub fn ls(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}
