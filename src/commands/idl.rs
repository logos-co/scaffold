//! `build idl`: regenerate a SPEL project's IDL.
//!
//! SPEL owns its IDL format (version 2 since spel 0.8, generated from the
//! program's core crate by `spel generate-idl`). The `Makefile` that `spel
//! init` writes knows the project's IDL file name and generator flags, so
//! scaffold drives `make idl` with the vendored `spel` instead of restating
//! that layout here. Only `--template spel` projects have an IDL; the default
//! template's programs are plain LEZ guests.

use std::path::Path;
use std::process::Command;

use anyhow::bail;

use crate::constants::{FRAMEWORK_KIND_SPEL, SPEL_BIN_REL_PATH};
use crate::model::Project;
use crate::process::{apply_host_cc_overrides, run_checked};
use crate::project::{load_project, resolve_repo_path, run_in_project_dir};
use crate::DynResult;

pub(crate) fn cmd_idl(project_dir: Option<&Path>) -> DynResult<()> {
    run_in_project_dir(project_dir, build_idl_for_current_project)
}

pub(crate) fn build_idl_for_current_project() -> DynResult<()> {
    let project = load_project()?;
    if project.config.framework.kind != FRAMEWORK_KIND_SPEL {
        bail!(
            "`build idl` only applies to `spel` projects; this one has framework.kind = `{}`.\n\
             Use `logos-scaffold build` for the framework-agnostic build, or start a SPEL \
             project with `logos-scaffold new <name> --template spel`.",
            project.config.framework.kind
        );
    }
    build_spel_idl(&project)
}

/// Run `make idl` in a SPEL project with the vendored `spel` binary. The
/// Makefile declares `SPEL ?= spel`, so the environment override makes it use
/// the pinned build even when another `spel` is on PATH.
pub(crate) fn build_spel_idl(project: &Project) -> DynResult<()> {
    let spel = resolve_repo_path(project, &project.config.spel, "spel")?.join(SPEL_BIN_REL_PATH);
    if !spel.exists() {
        bail!(
            "vendored spel binary not found at `{}`\nNext step: run `logos-scaffold setup` to build it.",
            spel.display()
        );
    }
    println!("Generating IDL via `make idl` (spel project)...");
    let mut cmd = Command::new("make");
    cmd.arg("idl").env("SPEL", &spel).current_dir(&project.root);
    apply_host_cc_overrides(&mut cmd);
    run_checked(&mut cmd, "make idl (spel project)")
}
