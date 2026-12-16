//! Caller-provided state seeding for test nodes.
//!
//! Integration tests usually construct a precise pre-state and need the
//! sequencer to start from that same world. The pinned sequencer offers two
//! ways to begin from caller-defined state, and this module wraps both — with
//! validation up front so an incompatible snapshot fails with a targeted error
//! instead of a confusing failure deep inside the node:
//!
//! 1. **Genesis seeding.** A fresh sequencer home is set up from a network
//!    config whose `genesis.actions` fund accounts. A seeded snapshot
//!    replaces the config's own `supply_account` / `supply_private_account`
//!    actions, so the node starts from exactly the snapshot's balances. A
//!    public account is funded through the evidence that identifies it — its
//!    initial signing key (`key`, 33-byte hex as `wallet account get --keys`
//!    prints it), since LEZ derives a public account id from that key and
//!    genesis cannot credit an id it cannot verify. A private account is
//!    funded by address with a pending credit its owner receives. Balance is
//!    the only seedable field either way. LEZ's built-in initial state is
//!    always present on top: its two test accounts (the localnet dev funder
//!    among them) keep their built-in balances whatever the seed says.
//! 2. **Home seeding.** A state directory holding a stopped node's sequencer
//!    home (`home/`, from a node started with `--preserve-work-dir`) is copied
//!    verbatim; the sequencer resumes from it exactly, data and nonces
//!    included.
//!
//! `lgs test-node state seed` validates a snapshot and produces a state
//! directory; `lgs test-node start --state <dir>` consumes either kind.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use crate::lez::SEQUENCER_HOME_CONFIG_FILE;
use crate::model::Project;
use crate::DynResult;

use super::copy_dir_recursive;
use super::pins::{resolve_test_node_pins, PinOverrides, TestNodePins};

/// On-disk marker of a genesis-seeded state directory.
pub(crate) const SEED_FILE: &str = "seed.json";
/// Directory of a home-seeded state directory (a node's sequencer home).
pub(crate) const SEED_HOME_DIR: &str = "home";

/// Snapshot format identifier written/accepted by this revision.
pub const STATE_SNAPSHOT_FORMAT: &str = "lgs-state-snapshot/2";
/// Account snapshot format produced by `test-node snapshot accounts` (for
/// comparisons; it names accounts by id, so it cannot seed a LEZ v0.4 node).
pub const ACCOUNT_SNAPSHOT_FORMAT: &str = "lgs-account-snapshot/1";
/// The LEZ state layout the pinned revision uses.
pub const STATE_FORMAT_VERSION: &str = "lez-v0.4";

/// Validation failures, distinguished per class so harnesses can branch.
#[derive(Debug, Error)]
pub enum SeedError {
    /// The input file's `format` marker is unknown or missing.
    #[error("snapshot format mismatch: {0}")]
    FormatMismatch(String),
    /// The snapshot needs state the pinned sequencer cannot seed.
    #[error("storage schema mismatch: {0}")]
    StorageSchemaMismatch(String),
    /// The snapshot was produced against a different LEZ pin.
    #[error("lez pin mismatch: {0}")]
    PinMismatch(String),
    /// An account inside the snapshot could not be decoded.
    #[error("account decode error: {0}")]
    AccountDecode(String),
}

/// What the current project pins accept as seedable state.
#[derive(Clone, Debug, Serialize)]
pub struct StateSchema {
    /// LEZ state layout of the pinned sequencer.
    pub state_format_version: String,
    /// LEZ ref the project pins.
    pub lez_ref: String,
    /// Resolved LEZ commit when the checkout is materialised.
    pub lez_commit: Option<String>,
    /// Inputs `state seed` accepts.
    pub accepted_inputs: Vec<String>,
    /// Fields of a seeded public account.
    pub public_account_fields: Vec<String>,
    /// Fields of a seeded private account.
    pub private_account_fields: Vec<String>,
    /// Sequencer config keys the seed is applied through.
    pub config_keys: Vec<String>,
}

impl StateSchema {
    /// Identify the exact snapshot shapes accepted by `project`'s pins.
    /// Internal entry point; the public path is
    /// [`crate::api::testnode::state_schema`], which takes an `api::Project`.
    pub(crate) fn for_project(project: &Project) -> DynResult<Self> {
        let pins = resolve_test_node_pins(project, &PinOverrides::default())?;
        Ok(Self {
            state_format_version: STATE_FORMAT_VERSION.to_string(),
            lez_ref: pins.lez_ref,
            lez_commit: pins.lez_resolved_commit,
            accepted_inputs: vec![
                format!("{STATE_SNAPSHOT_FORMAT} (JSON)"),
                format!(
                    "state directory containing a stopped node's sequencer home \
                     ({SEED_HOME_DIR}/{SEQUENCER_HOME_CONFIG_FILE})"
                ),
            ],
            public_account_fields: vec![
                "key".to_string(),
                "balance".to_string(),
                "account_id (optional, informational)".to_string(),
            ],
            private_account_fields: vec!["address".to_string(), "balance".to_string()],
            config_keys: vec!["genesis.actions".to_string()],
        })
    }
}

/// One public account to seed: the initial signing key that identifies it
/// and its balance.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublicSeedAccount {
    /// Initial signing key state, 33 bytes as 66 hex digits (key type byte +
    /// key commitment), as `wallet account get --keys` prints it.
    pub key: String,
    pub balance: u128,
    /// Base58 account id, for the reader; not used for seeding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

/// One private account to seed: a pending native credit its owner receives.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrivateSeedAccount {
    /// Base58 private account address.
    pub address: String,
    pub balance: u128,
}

/// A validated, typed in-memory state snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub format: String,
    /// LEZ commit the snapshot was produced against, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lez_commit: Option<String>,
    #[serde(default)]
    pub public_accounts: Vec<PublicSeedAccount>,
    #[serde(default)]
    pub private_accounts: Vec<PrivateSeedAccount>,
}

impl StateSnapshot {
    /// Build a snapshot from typed in-memory accounts.
    pub fn new(
        public_accounts: Vec<PublicSeedAccount>,
        private_accounts: Vec<PrivateSeedAccount>,
    ) -> Self {
        Self {
            format: STATE_SNAPSHOT_FORMAT.to_string(),
            lez_commit: None,
            public_accounts,
            private_accounts,
        }
    }

    /// Load and validate a snapshot file.
    pub fn from_file(path: &Path) -> Result<Self, SeedError> {
        let text = fs::read_to_string(path).map_err(|err| {
            SeedError::FormatMismatch(format!("cannot read {}: {err}", path.display()))
        })?;
        let value: Value = serde_json::from_str(&text).map_err(|err| {
            SeedError::FormatMismatch(format!("{} is not valid JSON: {err}", path.display()))
        })?;
        Self::from_json(&value)
    }

    /// Validate a snapshot from parsed JSON.
    pub fn from_json(value: &Value) -> Result<Self, SeedError> {
        let format = value.get("format").and_then(Value::as_str).ok_or_else(|| {
            SeedError::FormatMismatch(format!(
                "missing `format` field; expected {STATE_SNAPSHOT_FORMAT}"
            ))
        })?;
        if format != STATE_SNAPSHOT_FORMAT {
            let why = match format {
                "lgs-state-snapshot/1" => {
                    " (version 1 snapshots name public accounts by id, which LEZ v0.4 genesis \
                     cannot fund: add each account's initial `key`)"
                }
                ACCOUNT_SNAPSHOT_FORMAT => {
                    " (account snapshots are for comparing reads; to resume a node's full \
                     state, seed from its stopped work directory instead)"
                }
                _ => "",
            };
            return Err(SeedError::FormatMismatch(format!(
                "unsupported snapshot format `{format}`; this scaffold revision accepts \
                 {STATE_SNAPSHOT_FORMAT}{why}"
            )));
        }
        reject_unseedable_fields(value)?;
        let snapshot: Self = serde_json::from_value(value.clone())
            .map_err(|err| SeedError::AccountDecode(err.to_string()))?;
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Validate account encodings: 33-byte hex keys, 32-byte base58 ids.
    pub fn validate(&self) -> Result<(), SeedError> {
        for account in &self.public_accounts {
            let key = decode_hex(&account.key).ok_or_else(|| {
                SeedError::AccountDecode(format!("public account key `{}` is not hex", account.key))
            })?;
            if key.len() != 33 {
                return Err(SeedError::AccountDecode(format!(
                    "public account key `{}` has {} bytes, expected 33 (key type + commitment)",
                    account.key,
                    key.len()
                )));
            }
            if let Some(id) = &account.account_id {
                check_base58_id(id, "public account id")?;
            }
        }
        for account in &self.private_accounts {
            check_base58_id(&account.address, "private account address")?;
        }
        Ok(())
    }

    /// Write the seed into a network config's genesis: the seeded accounts
    /// replace the config's own supply actions, every other action is kept.
    pub(crate) fn apply_to_config(
        &self,
        config: &mut serde_json::Map<String, Value>,
    ) -> Result<(), SeedError> {
        let genesis = config
            .get_mut("genesis")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| {
                SeedError::StorageSchemaMismatch(
                    "the pinned network config has no `genesis` object".to_string(),
                )
            })?;
        let mut actions: Vec<Value> = genesis
            .get("actions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|action| {
                action.get("supply_account").is_none()
                    && action.get("supply_private_account").is_none()
            })
            .cloned()
            .collect();
        actions.extend(self.public_accounts.iter().map(|account| {
            json!({
                "supply_account": {
                    "recipient": { "identified": { "key": account.key.to_ascii_lowercase() } },
                    "balance": account.balance,
                }
            })
        }));
        actions.extend(self.private_accounts.iter().map(|account| {
            json!({
                "supply_private_account": {
                    "address": account.address,
                    "balance": account.balance,
                }
            })
        }));
        genesis.insert("actions".to_string(), Value::Array(actions));
        Ok(())
    }
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

fn check_base58_id(id: &str, what: &str) -> Result<(), SeedError> {
    let decoded = bs58::decode(id)
        .into_vec()
        .map_err(|err| SeedError::AccountDecode(format!("{what} `{id}` is not base58: {err}")))?;
    if decoded.len() != 32 {
        return Err(SeedError::AccountDecode(format!(
            "{what} `{id}` decodes to {} bytes, expected 32",
            decoded.len()
        )));
    }
    Ok(())
}

/// Result of `state seed`: a directory `test-node start --state` accepts,
/// plus the metadata tests need to verify the seeded state.
#[derive(Clone, Debug, Serialize)]
pub struct SeededState {
    /// The produced state directory.
    pub state_dir: PathBuf,
    /// LEZ commit the seed targets (the project's resolved pin), when the
    /// checkout is materialised.
    pub lez_commit: Option<String>,
    pub state_format_version: String,
    pub public_account_count: usize,
    pub private_account_count: usize,
    /// `config` (genesis seeding) or `home` (sequencer-home copy).
    pub seed_kind: String,
    pub warnings: Vec<String>,
}

/// Validate `input` (snapshot file, or a directory holding a sequencer home)
/// and produce a state directory under `output_dir` (or a fresh directory
/// next to the project's test nodes).
pub fn seed_state(
    project: &Project,
    input: &Path,
    output_dir: Option<&Path>,
) -> DynResult<SeededState> {
    let pins = resolve_test_node_pins(project, &PinOverrides::default())?;

    // Validate everything before touching the filesystem, so a rejected
    // input leaves no empty state directory behind.
    let plan = plan_seed(input, &pins)?;

    let (state_dir, created) = match output_dir {
        Some(dir) => {
            let created = !dir.exists();
            fs::create_dir_all(dir)?;
            (dir.to_path_buf(), created)
        }
        None => {
            let base = project.root.join(super::TEST_NODES_REL_DIR).join("seeds");
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let dir = base.join(format!("seed-{stamp}-{}", std::process::id()));
            fs::create_dir_all(&dir)?;
            (dir, true)
        }
    };

    let written = write_seed(plan, &state_dir, &pins);
    if written.is_err() && created {
        // Best effort: don't leave a half-written directory we made ourselves.
        // A caller-provided directory that already existed is never removed.
        let _ = fs::remove_dir_all(&state_dir);
    }
    written
}

/// What a validated seed input will write.
enum SeedPlan {
    /// A sequencer home, copied verbatim.
    Home(PathBuf),
    /// A snapshot file, normalized and written as `seed.json`.
    Config {
        snapshot: StateSnapshot,
        warnings: Vec<String>,
    },
}

/// A directory's sequencer home: the directory itself, or its `home/`.
pub(crate) fn find_home(dir: &Path) -> Option<PathBuf> {
    [dir.join(SEED_HOME_DIR), dir.to_path_buf()]
        .into_iter()
        .find(|candidate| candidate.join(SEQUENCER_HOME_CONFIG_FILE).is_file())
}

/// Validate `input` against the project's pins without writing anything.
fn plan_seed(input: &Path, pins: &TestNodePins) -> DynResult<SeedPlan> {
    if input.is_dir() {
        let home = find_home(input).ok_or_else(|| {
            SeedError::FormatMismatch(format!(
                "{} is neither a snapshot file nor a directory holding a sequencer home (no \
                 {SEQUENCER_HOME_CONFIG_FILE} in it or in its {SEED_HOME_DIR}/)",
                input.display()
            ))
        })?;
        return Ok(SeedPlan::Home(home));
    }

    let snapshot = StateSnapshot::from_file(input)?;
    let mut warnings = Vec::new();

    if let (Some(snapshot_commit), Some(project_commit)) =
        (&snapshot.lez_commit, &pins.lez_resolved_commit)
    {
        if snapshot_commit != project_commit {
            return Err(SeedError::PinMismatch(format!(
                "snapshot was produced against LEZ {snapshot_commit}, but the project pins \
                 {project_commit}. Re-export the snapshot against the project pin, or update \
                 the snapshot's `lez_commit`."
            ))
            .into());
        }
    } else if snapshot.lez_commit.is_none() {
        warnings.push(
            "snapshot carries no `lez_commit`; pin compatibility was not verified".to_string(),
        );
    }

    let snapshot = StateSnapshot {
        lez_commit: pins.lez_resolved_commit.clone().or(snapshot.lez_commit),
        ..snapshot
    };
    Ok(SeedPlan::Config { snapshot, warnings })
}

/// Write a validated seed into `state_dir`.
fn write_seed(plan: SeedPlan, state_dir: &Path, pins: &TestNodePins) -> DynResult<SeededState> {
    match plan {
        SeedPlan::Home(home) => {
            copy_dir_recursive(&home, &state_dir.join(SEED_HOME_DIR))?;
            Ok(SeededState {
                state_dir: state_dir.to_path_buf(),
                lez_commit: pins.lez_resolved_commit.clone(),
                state_format_version: STATE_FORMAT_VERSION.to_string(),
                public_account_count: 0,
                private_account_count: 0,
                seed_kind: "home".to_string(),
                warnings: vec![
                    "sequencer homes are copied verbatim; account counts are not inspected"
                        .to_string(),
                ],
            })
        }
        SeedPlan::Config { snapshot, warnings } => {
            fs::write(
                state_dir.join(SEED_FILE),
                format!("{}\n", serde_json::to_string_pretty(&snapshot)?),
            )?;
            Ok(SeededState {
                state_dir: state_dir.to_path_buf(),
                lez_commit: snapshot.lez_commit.clone(),
                state_format_version: STATE_FORMAT_VERSION.to_string(),
                public_account_count: snapshot.public_accounts.len(),
                private_account_count: snapshot.private_accounts.len(),
                seed_kind: "config".to_string(),
                warnings,
            })
        }
    }
}

/// Load the seed snapshot from a state directory, when present.
pub(crate) fn load_seed_from_state_dir(state_dir: &Path) -> DynResult<Option<StateSnapshot>> {
    let path = state_dir.join(SEED_FILE);
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(StateSnapshot::from_file(&path)?))
}

/// Genesis funds a balance and nothing else. Serde would silently drop any
/// other field, seeding an account without it; reject it up front instead.
fn reject_unseedable_fields(value: &Value) -> Result<(), SeedError> {
    for (list, allowed) in [
        ("public_accounts", &["key", "balance", "account_id"][..]),
        ("private_accounts", &["address", "balance"][..]),
    ] {
        let Some(entries) = value.get(list).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(fields) = entry.as_object() else {
                continue;
            };
            let extra: Vec<String> = fields
                .keys()
                .filter(|key| !allowed.contains(&key.as_str()))
                .map(|key| format!("`{key}`"))
                .collect();
            if !extra.is_empty() {
                return Err(SeedError::StorageSchemaMismatch(format!(
                    "a {list} entry sets {}; LEZ genesis can seed {} only. Seed from a stopped \
                     node's sequencer home instead for full-fidelity state.",
                    extra.join(", "),
                    allowed.join(", ")
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "00346980052d24464b9669f2bd0cdec4d441c3ff3b358ffcc9477a5247a096f84c";
    const ADDRESS: &str = "44KVvzvh2ephQU9aR5snboGUXKgS1FnPYh1W4KZKwmhm";

    fn snapshot_json() -> Value {
        json!({
            "format": STATE_SNAPSHOT_FORMAT,
            "public_accounts": [{ "key": KEY, "balance": 500 }],
            "private_accounts": [{ "address": ADDRESS, "balance": 7 }],
        })
    }

    #[test]
    fn snapshot_validates_and_replaces_the_configs_supply_actions() {
        let snapshot = StateSnapshot::from_json(&snapshot_json()).unwrap();
        let mut config = json!({
            "genesis": {
                "salt": "11",
                "actions": [
                    { "supply_account": { "recipient": { "identified": { "key": "00aa" } }, "balance": 1 } },
                    { "supply_private_account": { "address": "x", "balance": 1 } },
                    { "stake_sequencer": { "sequencer_key": "k" } }
                ]
            }
        });
        snapshot
            .apply_to_config(config.as_object_mut().unwrap())
            .unwrap();
        let actions = config["genesis"]["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 3, "{actions:?}");
        assert!(actions[0].get("stake_sequencer").is_some(), "others kept");
        assert_eq!(
            actions[1]["supply_account"]["recipient"]["identified"]["key"],
            KEY
        );
        assert_eq!(actions[2]["supply_private_account"]["address"], ADDRESS);
        assert_eq!(config["genesis"]["salt"], "11");
    }

    #[test]
    fn unseedable_fields_and_old_formats_are_rejected() {
        let mut value = snapshot_json();
        value["public_accounts"][0]["nonce"] = json!(3);
        assert!(matches!(
            StateSnapshot::from_json(&value).unwrap_err(),
            SeedError::StorageSchemaMismatch(_)
        ));

        let mut value = snapshot_json();
        value["format"] = json!("lgs-state-snapshot/1");
        assert!(matches!(
            StateSnapshot::from_json(&value).unwrap_err(),
            SeedError::FormatMismatch(_)
        ));

        let mut value = snapshot_json();
        value["public_accounts"][0]["key"] = json!("00ff");
        assert!(matches!(
            StateSnapshot::from_json(&value).unwrap_err(),
            SeedError::AccountDecode(_)
        ));
    }

    #[test]
    fn find_home_accepts_a_home_or_a_dir_holding_one() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(find_home(tmp.path()).is_none());
        let home = tmp.path().join(SEED_HOME_DIR);
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join(SEQUENCER_HOME_CONFIG_FILE), "{}").unwrap();
        assert_eq!(find_home(tmp.path()), Some(home.clone()));
        assert_eq!(find_home(&home), Some(home));
    }
}
