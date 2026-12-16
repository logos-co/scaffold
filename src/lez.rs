//! What scaffold knows about the pinned LEZ release.
//!
//! Scaffold supports exactly one LEZ release at a time (see
//! [`crate::constants::DEFAULT_LEZ`]); every fact below is that release's,
//! and this module is the one place to revisit on a pin bump. Nothing here
//! tries to cope with an older layout or CLI.
//!
//! The local chain is LEZ's standalone sequencer: `sequencer_service` built
//! with its `standalone` feature, which mocks the Bedrock (logos-blockchain)
//! settlement layer so a developer machine needs no blockchain node, indexer
//! or Docker. The sequencer runs out of a *home* directory that
//! `sequencer_service setup` creates from a network config; scaffold keeps
//! that home inside the project (`.scaffold/localnet/home`) so the chain never
//! lives in the shared LEZ checkout.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context};
use serde_json::{json, Map, Value};

use crate::DynResult;

/// One cargo invocation for both binaries, so their shared dependency graph
/// builds once. `sequencer_service/standalone` swaps the Bedrock client for a
/// mock; without it the sequencer waits for a logos-blockchain node at
/// `bedrock_config.node_url` that a developer machine does not run.
pub(crate) const LEZ_BUILD_ARGS: &[&str] = &[
    "build",
    "--release",
    "--features",
    "sequencer_service/standalone",
    "-p",
    "sequencer_service",
    "-p",
    "wallet",
];

/// The network config the local sequencer home is set up from.
pub(crate) const SEQUENCER_NETWORK_CONFIG_REL_PATH: &str =
    "lez/sequencer/service/networks/local.json";
/// The wallet config the project wallet home starts from.
pub(crate) const WALLET_CONFIG_REL_PATH: &str = "lez/wallet/configs/debug/wallet_config.json";

/// File name of the wallet config inside a wallet home.
pub(crate) const WALLET_CONFIG_FILE: &str = "wallet_config.json";

/// Public key of the funded key in LEZ's local Bedrock node config
/// (`BEDROCK_FUNDING_PUBLIC_KEY` in LEZ's Justfile). `sequencer_service setup`
/// requires one; the standalone sequencer never spends from it.
pub(crate) const BEDROCK_FUNDING_PUBLIC_KEY: &str =
    "2e03b2eff5a45478e7e79668d2a146cf2c5c7925bce927f2b1c67f2ab4fc0d26";

/// The dev account `networks/local.json` funds at genesis, and its well-known
/// secret (LEZ's own program-deployment tutorial imports it). Scaffold's
/// localnet has no faucet; `wallet topup` transfers from this account.
pub(crate) const DEV_FUNDER_SECRET: &str =
    "10a26a9aec7d34b82364eeae45c5294dbb0a764b000b94eeb9b58511dc487c4d";
pub(crate) const DEV_FUNDER_ACCOUNT_ID: &str = "7VDm7YRPvimbZgCzuFqCGf6RwPsTV3XY5W9DzT71oain";

/// Seconds between blocks on a scaffold localnet. LEZ's local config makes a
/// block every 15 s, so every wallet command that waits for inclusion takes
/// that long; a short interval keeps the inner loop fast.
pub(crate) const LOCALNET_BLOCK_INTERVAL: &str = "2s";

/// File name of the config a sequencer home holds (written by `setup`).
pub(crate) const SEQUENCER_HOME_CONFIG_FILE: &str = "sequencer_config.json";

/// The network config scaffold sets the localnet home up from: LEZ's
/// `local.json` with fast blocks, gossip off and the ops (metrics) server
/// off. Gossip is how a committee of sequencers finds each other; a single
/// standalone node needs none. The ops server defaults to `0.0.0.0:9000`
/// when the config does not name an address (`null` turns it off), so left
/// alone every sequencer scaffold starts would listen on all interfaces and
/// the second one — a test node next to the localnet — would die on the
/// bind.
pub(crate) fn localnet_network_config(lez: &Path) -> DynResult<Value> {
    let path = lez.join(SEQUENCER_NETWORK_CONFIG_REL_PATH);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("failed to read LEZ network config {}", path.display()))?;
    let mut doc: Value = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let Some(obj) = doc.as_object_mut() else {
        bail!(
            "LEZ network config is not a JSON object: {}",
            path.display()
        );
    };
    obj.insert(
        "block_create_timeout".to_string(),
        Value::String(LOCALNET_BLOCK_INTERVAL.to_string()),
    );
    obj.remove("gossip");
    obj.insert("metrics_listen_address".to_string(), Value::Null);
    Ok(doc)
}

/// Create a sequencer home at `home` from `network_config` (a JSON document),
/// keeping its genesis so the first `start` creates the chain. A home that is
/// already set up is left alone.
pub(crate) fn ensure_sequencer_home(
    sequencer_bin: &Path,
    home: &Path,
    network_config: &Value,
) -> DynResult<()> {
    if home.join(SEQUENCER_HOME_CONFIG_FILE).is_file() {
        return Ok(());
    }
    let parent = home
        .parent()
        .with_context(|| format!("sequencer home has no parent: {}", home.display()))?;
    fs::create_dir_all(parent)?;
    let template = parent.join("network_config.json");
    crate::state::write_text_atomic(
        &template,
        &format!("{}\n", serde_json::to_string_pretty(network_config)?),
    )?;
    let mut cmd = Command::new(sequencer_bin);
    cmd.arg("setup")
        .arg(home)
        .arg("--config")
        .arg(&template)
        .arg("--funding-public-key")
        .arg(BEDROCK_FUNDING_PUBLIC_KEY)
        .arg("--create-channel");
    // Captured, not streamed: `setup` prints the channel key and staking
    // notes, which mean nothing for a local chain and would corrupt the
    // `--json` output of `localnet` and `test-node` commands. A failure
    // still carries the output in its error.
    crate::process::run_capture(&mut cmd, "sequencer_service setup")?;
    Ok(())
}

/// Arguments for `sequencer_service start` serving RPC on loopback `port`.
/// The RPC has no caller auth (LEZ's own help says so), so it never listens
/// beyond `127.0.0.1`.
pub(crate) fn sequencer_start_args(home: &Path, port: u16) -> Vec<std::ffi::OsString> {
    vec![
        "start".into(),
        home.into(),
        "--rpc-listen-address".into(),
        format!("127.0.0.1:{port}").into(),
    ]
}

/// The wallet config for a project wallet home that talks to the localnet on
/// `port`: LEZ's debug config with the sequencer address moved to that port
/// and short polling, so a command waiting for inclusion returns about a
/// block after its transaction lands instead of on LEZ's 30 s poll.
pub(crate) fn project_wallet_config(lez: &Path, port: u16) -> DynResult<Value> {
    let path = lez.join(WALLET_CONFIG_REL_PATH);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("failed to read LEZ wallet config {}", path.display()))?;
    let mut doc: Value = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let obj = doc
        .as_object_mut()
        .with_context(|| format!("LEZ wallet config is not a JSON object: {}", path.display()))?;
    point_wallet_config_at(obj, port);
    obj.insert("seq_poll_timeout".to_string(), json!(LOCALNET_POLL.0));
    obj.insert("seq_tx_poll_max_blocks".to_string(), json!(LOCALNET_POLL.1));
    Ok(doc)
}

/// The wallet's confirmation polling as LEZ ships it, sized for a testnet's
/// slow blocks: its debug config's values, and `WalletConfig`'s defaults
/// (which the wallet writes itself into a home that has no config). With
/// these every confirmed transaction on a localnet waits 12-30 s, and a
/// deploy (five transactions) a minute or more.
const LEZ_POLL_DEFAULTS: &[(&str, u64)] = &[("30s", 15), ("12s", 5)];

/// Poll for inclusion every second, for up to a minute of localnet blocks
/// (one every [`LOCALNET_BLOCK_INTERVAL`]).
const LOCALNET_POLL: (&str, u64) = ("1s", 60);

/// Re-tune a config whose polling is missing or still one of LEZ's defaults;
/// a value the developer chose is kept. Returns whether it changed anything.
fn tune_wallet_polling(obj: &mut Map<String, Value>) -> bool {
    let current = (
        obj.get("seq_poll_timeout").and_then(Value::as_str),
        obj.get("seq_tx_poll_max_blocks").and_then(Value::as_u64),
    );
    let stock = match current {
        (None, None) => true,
        (Some(t), Some(b)) => LEZ_POLL_DEFAULTS.contains(&(t, b)),
        _ => false,
    };
    if !stock {
        return false;
    }
    obj.insert("seq_poll_timeout".to_string(), json!(LOCALNET_POLL.0));
    obj.insert("seq_tx_poll_max_blocks".to_string(), json!(LOCALNET_POLL.1));
    true
}

/// Point a wallet config's sequencer at the localnet on `port`.
pub(crate) fn point_wallet_config_at(obj: &mut Map<String, Value>, port: u16) {
    let sequencer = obj
        .entry("sequencer")
        .or_insert_with(|| Value::Object(Map::new()));
    if !sequencer.is_object() {
        *sequencer = Value::Object(Map::new());
    }
    if let Some(sequencer) = sequencer.as_object_mut() {
        sequencer.insert(
            "sequencer_addr".to_string(),
            Value::String(format!("http://127.0.0.1:{port}")),
        );
    }
}

/// The sequencer address a wallet config names (`sequencer.sequencer_addr`).
pub(crate) fn wallet_config_sequencer_addr(wallet_config: &Value) -> Option<String> {
    wallet_config
        .get("sequencer")
        .and_then(|s| s.get("sequencer_addr"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|addr| !addr.is_empty())
        .map(str::to_string)
}

/// Write (or re-point) the project wallet config in `wallet_home` for the
/// localnet on `port`. An existing config keeps everything but its sequencer
/// address, so a developer's own edits survive a port change.
pub(crate) fn prepare_wallet_home(lez: &Path, wallet_home: &Path, port: u16) -> DynResult<PathBuf> {
    fs::create_dir_all(wallet_home)?;
    let path = wallet_home.join(WALLET_CONFIG_FILE);
    let doc = if path.is_file() {
        let text = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let mut doc: Value = serde_json::from_str(&text)
            .with_context(|| format!("failed to parse wallet config {}", path.display()))?;
        let points_here = wallet_config_sequencer_addr(&doc).as_deref()
            == Some(format!("http://127.0.0.1:{port}").as_str());
        let obj = doc
            .as_object_mut()
            .with_context(|| format!("wallet config is not a JSON object: {}", path.display()))?;
        // A config the wallet wrote itself (it does, into a home without
        // one) carries LEZ's testnet polling: re-tune it on every setup.
        let tuned = tune_wallet_polling(obj);
        if points_here && !tuned {
            return Ok(path);
        }
        point_wallet_config_at(obj, port);
        doc
    } else {
        project_wallet_config(lez, port)?
    };
    crate::state::write_text_atomic(&path, &format!("{}\n", serde_json::to_string_pretty(&doc)?))?;
    Ok(path)
}

/// Manifests a project's own code names LEZ in, relative to its root: the
/// default template's workspace and guest crates, and a spel project's guest.
const PROJECT_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "methods/Cargo.toml",
    "methods/guest/Cargo.toml",
    "guest/Cargo.toml",
];

/// A LEZ git dependency of the project's own code that is not on the pinned
/// LEZ. The localnet and wallet are built from the pin, and LEZ binds
/// signatures to the chain, so such code builds but is refused at runtime.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StaleLezDependency {
    pub(crate) manifest: String,
    pub(crate) dependency: String,
    /// `rev = …`, `tag = …` or `branch = …` as written (or `no ref`).
    pub(crate) reference: String,
}

/// The project's LEZ git dependencies that do not point at `pin`. A `tag`
/// counts as the pin when it is `pin_tag` (the tag the pin is a release of).
pub(crate) fn stale_lez_dependencies(
    project_root: &Path,
    pin: &str,
    pin_tag: Option<&str>,
) -> Vec<StaleLezDependency> {
    let mut stale = Vec::new();
    for manifest in PROJECT_MANIFESTS {
        let Ok(text) = fs::read_to_string(project_root.join(manifest)) else {
            continue;
        };
        let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
            continue;
        };
        let workspace_deps = doc
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .and_then(toml_edit::Item::as_table_like);
        let tables = ["dependencies", "dev-dependencies", "build-dependencies"]
            .into_iter()
            .filter_map(|key| doc.get(key).and_then(toml_edit::Item::as_table_like))
            .chain(workspace_deps);
        for table in tables {
            for (name, item) in table.iter() {
                let Some(dep) = item.as_table_like() else {
                    continue;
                };
                let field = |key: &str| dep.get(key).and_then(toml_edit::Item::as_str);
                if !field("git").is_some_and(|git| git.contains("logos-execution-zone")) {
                    continue;
                }
                let on_pin = match (field("rev"), field("tag")) {
                    (Some(rev), _) => rev.len() >= 7 && pin.starts_with(rev),
                    (None, Some(tag)) => Some(tag) == pin_tag,
                    (None, None) => false,
                };
                if on_pin {
                    continue;
                }
                let reference = ["rev", "tag", "branch"]
                    .into_iter()
                    .find_map(|key| field(key).map(|v| format!("{key} = {v}")))
                    .unwrap_or_else(|| "no ref".to_string());
                stale.push(StaleLezDependency {
                    manifest: manifest.to_string(),
                    dependency: name.to_string(),
                    reference,
                });
            }
        }
    }
    stale
}

/// One line naming the stale dependencies, for `doctor` and `init`.
/// Dependencies sharing a manifest and reference are listed together.
pub(crate) fn describe_stale_lez_dependencies(stale: &[StaleLezDependency]) -> String {
    let mut groups: Vec<(&str, &str, Vec<&str>)> = Vec::new();
    for d in stale {
        match groups
            .iter_mut()
            .find(|(manifest, reference, _)| *manifest == d.manifest && *reference == d.reference)
        {
            Some((_, _, names)) => names.push(&d.dependency),
            None => groups.push((&d.manifest, &d.reference, vec![&d.dependency])),
        }
    }
    groups
        .iter()
        .map(|(manifest, reference, names)| {
            format!("{manifest}: {} ({reference})", names.join(", "))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_lez() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let net = tmp.path().join(SEQUENCER_NETWORK_CONFIG_REL_PATH);
        fs::create_dir_all(net.parent().unwrap()).unwrap();
        fs::write(
            &net,
            r#"{"home":".","block_create_timeout":"15s","gossip":{"listen_addr":"/ip4/0.0.0.0/udp/0/quic-v1"},"genesis":{"salt":"11"}}"#,
        )
        .unwrap();
        let wallet = tmp.path().join(WALLET_CONFIG_REL_PATH);
        fs::create_dir_all(wallet.parent().unwrap()).unwrap();
        fs::write(
            &wallet,
            r#"{"sequencer":{"sequencer_addr":"http://127.0.0.1:3040"},"seq_poll_timeout":"30s","seq_tx_poll_max_blocks":15}"#,
        )
        .unwrap();
        tmp
    }

    #[test]
    fn localnet_network_config_speeds_up_blocks_and_drops_gossip() {
        let lez = fake_lez();
        let cfg = localnet_network_config(lez.path()).unwrap();
        assert_eq!(cfg["block_create_timeout"], LOCALNET_BLOCK_INTERVAL);
        assert!(cfg.get("gossip").is_none());
        assert!(
            cfg["metrics_listen_address"].is_null(),
            "explicit null turns the ops server off"
        );
        assert_eq!(cfg["genesis"]["salt"], "11", "genesis is kept");
    }

    #[test]
    fn start_args_keep_the_rpc_on_loopback_at_the_configured_port() {
        let args = sequencer_start_args(Path::new("/p/home"), 3071);
        let args: Vec<_> = args
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            args,
            ["start", "/p/home", "--rpc-listen-address", "127.0.0.1:3071"]
        );
    }

    /// The wallet writes LEZ's own defaults into a home that has no config;
    /// setup re-tunes them for the localnet's 2 s blocks, and only them.
    #[test]
    fn prepare_wallet_home_retunes_a_config_the_wallet_wrote_itself() {
        let lez = fake_lez();
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(WALLET_CONFIG_FILE);
        fs::write(
            &path,
            r#"{"sequencer":{"sequencer_addr":"http://127.0.0.1:3071"},"seq_poll_timeout":"12s","seq_tx_poll_max_blocks":5,"gas_limit":7}"#,
        )
        .unwrap();
        prepare_wallet_home(lez.path(), home.path(), 3071).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["seq_poll_timeout"], "1s");
        assert_eq!(doc["seq_tx_poll_max_blocks"], 60);
        assert_eq!(doc["gas_limit"], 7);

        // A developer's own choice is not a LEZ default: kept.
        fs::write(
            &path,
            r#"{"sequencer":{"sequencer_addr":"http://127.0.0.1:3071"},"seq_poll_timeout":"3s","seq_tx_poll_max_blocks":9}"#,
        )
        .unwrap();
        prepare_wallet_home(lez.path(), home.path(), 3071).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["seq_poll_timeout"], "3s");
        assert_eq!(doc["seq_tx_poll_max_blocks"], 9);
    }

    #[test]
    fn prepare_wallet_home_points_the_wallet_at_the_project_port() {
        let lez = fake_lez();
        let home = tempfile::tempdir().unwrap();
        let path = prepare_wallet_home(lez.path(), home.path(), 3071).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            wallet_config_sequencer_addr(&doc).as_deref(),
            Some("http://127.0.0.1:3071")
        );
        assert_eq!(doc["seq_poll_timeout"], "1s");

        // A later port change re-points it and keeps the rest.
        let mut edited = doc.clone();
        edited["seq_poll_timeout"] = json!("5s");
        fs::write(&path, edited.to_string()).unwrap();
        prepare_wallet_home(lez.path(), home.path(), 3072).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            wallet_config_sequencer_addr(&doc).as_deref(),
            Some("http://127.0.0.1:3072")
        );
        assert_eq!(doc["seq_poll_timeout"], "5s");
    }

    #[test]
    fn stale_lez_dependencies_flags_code_on_another_lez() {
        let dir = tempfile::tempdir().unwrap();
        let git = "https://github.com/logos-blockchain/logos-execution-zone.git";
        fs::write(
            dir.path().join("Cargo.toml"),
            format!(
                "[workspace.dependencies]\n\
                 lee = {{ git = \"{git}\", rev = \"47eba256479f6f785acbd138834340703cd03401\" }}\n\
                 common = {{ git = \"{git}\", rev = \"3478211\" }}\n\
                 serde = \"1\"\n"
            ),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("guest")).unwrap();
        fs::write(
            dir.path().join("guest/Cargo.toml"),
            format!("[dependencies]\nlee_core = {{ git = \"{git}\", tag = \"v0.4.1\" }}\n"),
        )
        .unwrap();
        let pin = "347821138182b9daf09b5a8472ef003d959f51b2";

        let stale = stale_lez_dependencies(dir.path(), pin, Some("v0.4.1"));
        assert_eq!(
            stale,
            vec![StaleLezDependency {
                manifest: "Cargo.toml".to_string(),
                dependency: "lee".to_string(),
                reference: "rev = 47eba256479f6f785acbd138834340703cd03401".to_string(),
            }]
        );
        // Without the release tag, a tag reference is not provably the pin.
        let untagged = stale_lez_dependencies(dir.path(), pin, None);
        assert_eq!(untagged.len(), 2);
        assert_eq!(
            describe_stale_lez_dependencies(&untagged),
            "Cargo.toml: lee (rev = 47eba256479f6f785acbd138834340703cd03401); \
             guest/Cargo.toml: lee_core (tag = v0.4.1)"
        );
    }
}
