//! Where a project's programs live on chain.
//!
//! On LEZ a deployed program is addressed by its `program_loader` header
//! account, which only exists once the deploy lands — it is not derivable from
//! the binary. `deploy` records each program's address here so `run` hooks
//! (`SCAFFOLD_PROGRAM_ID`), the TUI and later commands can find it.
//! `localnet reset` wipes the chain, so it clears this file too.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::DynResult;

pub(crate) const DEPLOYMENTS_REL: &str = ".scaffold/state/deployments.json";

pub(crate) fn deployments_path(project_root: &Path) -> PathBuf {
    project_root.join(DEPLOYMENTS_REL)
}

/// Program name → on-chain address (base58 header account). Empty when
/// nothing was deployed or the file is unreadable.
pub(crate) fn read_deployments(project_root: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(deployments_path(project_root))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub(crate) fn record_deployment(
    project_root: &Path,
    program: &str,
    address: &str,
) -> DynResult<()> {
    let mut all = read_deployments(project_root);
    all.insert(program.to_string(), address.to_string());
    let path = deployments_path(project_root);
    crate::state::write_text_atomic(&path, &format!("{}\n", serde_json::to_string_pretty(&all)?))
        .with_context(|| format!("failed to write {}", path.display()))
}

pub(crate) fn clear_deployments(project_root: &Path) -> DynResult<()> {
    match std::fs::remove_file(deployments_path(project_root)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).context("failed to clear deployments.json"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_clear() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read_deployments(tmp.path()).is_empty());
        record_deployment(tmp.path(), "hello_world", "Addr1").unwrap();
        record_deployment(tmp.path(), "other", "Addr2").unwrap();
        record_deployment(tmp.path(), "hello_world", "Addr3").unwrap();
        let all = read_deployments(tmp.path());
        assert_eq!(all["hello_world"], "Addr3");
        assert_eq!(all["other"], "Addr2");
        clear_deployments(tmp.path()).unwrap();
        clear_deployments(tmp.path()).unwrap();
        assert!(read_deployments(tmp.path()).is_empty());
    }
}
