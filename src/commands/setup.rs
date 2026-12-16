use std::path::Path;
use std::process::Command;

use crate::constants::WALLET_BIN_REL_PATH;
use crate::lez::{prepare_wallet_home, LEZ_BUILD_ARGS};
use crate::model::RepoRef;
use crate::process::run_checked;
use crate::project::{ensure_dir_exists, load_project, resolve_repo_path};
use crate::repo::{sync_repo_to_pin_at_path_with_opts, RepoSyncOptions};
use crate::DynResult;

use super::wallet_support::ensure_project_wallet;

pub(crate) fn cmd_setup() -> DynResult<()> {
    // Load project first so an outdated scaffold.toml gets the canonical
    // "run `lgs init`" hint before anything else.
    let project = load_project()?;
    setup_for_project(&project)
}

/// Sync pinned repos, build the project-local binaries (standalone
/// sequencer, wallet, spel), and prepare the project wallet. Streams build
/// progress to stdout; failures surface as typed `CommandFailed` errors where
/// an external command is at fault.
pub(crate) fn setup_for_project(project: &crate::model::Project) -> DynResult<()> {
    let lez = resolve_repo_path(project, &project.config.lez, "lez")?;
    let spel = resolve_repo_path(project, &project.config.spel, "spel")?;

    sync_pinned_repo(&project.config.lez, &lez, "lez")?;
    ensure_dir_exists(&lez, "lez")?;
    let mut lez_build = Command::new("cargo");
    lez_build.current_dir(&lez).args(LEZ_BUILD_ARGS);
    run_checked(
        &mut lez_build,
        "build sequencer_service (standalone) and wallet",
    )?;

    sync_pinned_repo(&project.config.spel, &spel, "spel")?;
    ensure_dir_exists(&spel, "spel")?;
    let mut spel_build = Command::new("cargo");
    spel_build
        .current_dir(&spel)
        .args(["build", "--release", "-p", "spel"]);
    run_checked(&mut spel_build, "build spel")?;

    let wallet_home = project.root.join(&project.config.wallet_home_dir);
    prepare_wallet_home(&lez, &wallet_home, project.config.localnet.port)?;
    ensure_project_wallet(&project.root, &wallet_home, &lez.join(WALLET_BIN_REL_PATH))?;

    println!("setup complete");
    Ok(())
}

/// Sync the cloned repo to its pinned commit at `path`.
///
/// Sync mode is decided by `repo.path`: empty → cache-managed (auto-reclone
/// when origin drifts, since the directory is scaffold-owned); non-empty →
/// vendored or user-overridden, where we refuse to silently rewrite the
/// developer's checkout on origin mismatch.
fn sync_pinned_repo(repo: &RepoRef, path: &Path, label: &str) -> DynResult<()> {
    let opts = if repo.path.is_empty() {
        RepoSyncOptions::auto_reclone_cache_repo()
    } else {
        RepoSyncOptions::fail_on_source_mismatch()
    };
    sync_repo_to_pin_at_path_with_opts(path, &repo.source, &repo.pin, label, opts)
}

#[cfg(test)]
mod tests {
    use crate::lez::LEZ_BUILD_ARGS;

    /// `sequencer_service/standalone` is load-bearing: without it the
    /// sequencer waits for a logos-blockchain node a developer box does not
    /// run, and `localnet start` times out (#101 for the 0.2 equivalent).
    #[test]
    fn lez_build_uses_the_standalone_sequencer_feature() {
        assert!(
            LEZ_BUILD_ARGS
                .windows(2)
                .any(|w| w == ["--features", "sequencer_service/standalone"]),
            "{LEZ_BUILD_ARGS:?}"
        );
        for package in ["sequencer_service", "wallet"] {
            assert!(
                LEZ_BUILD_ARGS.windows(2).any(|w| w == ["-p", package]),
                "{package} must be built: {LEZ_BUILD_ARGS:?}"
            );
        }
    }
}
