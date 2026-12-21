//! Isolated, short-lived sequencer test nodes.
//!
//! Unlike `localnet` — one long-lived developer sequencer per project, on a
//! fixed port — a test node is
//! an independent sequencer instance with its own RPC port, patched config,
//! database, log file, and runtime directory. Test nodes are designed for
//! integration tests: repeatable startup, isolated state, dynamic ports,
//! machine-readable output, and clean teardown.
//!
//! Each node lives in a runtime directory (default
//! `<project>/.scaffold/test-nodes/<id>`) containing:
//!
//! - `home/` — the node's sequencer home: config, keys and chain database,
//!   set up from LEZ's local network config (or copied from a seeded state
//!   directory);
//! - `sequencer.log` — captured stdout/stderr;
//! - `node.json` — node metadata used by `status` / `stop` and by handles
//!   reconnecting from another process.

pub mod accounts;
pub mod blocks;
pub mod client;
pub mod pins;
pub mod state;
#[cfg(test)]
pub(crate) mod test_support;

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::commands::localnet::find_r0vm_path_for_lez;
use crate::commands::wallet_support::{rpc_get_last_block_id, RpcReachabilityError};
use crate::constants::SEQUENCER_BIN_REL_PATH;
use crate::error::BlockTimingValidationError;
use crate::lez::{ensure_sequencer_home, localnet_network_config, sequencer_start_args};
use crate::model::Project;
use crate::process::{pid_running, port_open, spawn_to_log, wait_for_pid_exit};
use crate::project::resolve_repo_path;
use crate::DynResult;

/// Project-relative directory holding test-node runtime directories.
pub(crate) const TEST_NODES_REL_DIR: &str = ".scaffold/test-nodes";

/// Metadata file written into every node runtime directory.
const NODE_META_FILE: &str = "node.json";

/// Default seconds to wait for a test node to become healthy.
pub const DEFAULT_TEST_NODE_TIMEOUT_SEC: u64 = 60;

/// Minimum accepted block timing override, in milliseconds.
pub const MIN_BLOCK_TIMING_TIMEOUT_MS: u64 = 1;

/// Maximum accepted block timing override, in milliseconds.
pub const MAX_BLOCK_TIMING_TIMEOUT_MS: u64 = 3_600_000;

/// How the RPC port for a test node is chosen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PortSelection {
    /// Pick an unused localhost port automatically (reported in
    /// [`TestNodeInfo::rpc_url`]).
    #[default]
    Auto,
    /// Bind exactly this port; fails fast if it is already in use.
    Fixed(u16),
}

/// Configuration for starting a test node.
#[derive(Clone, Debug, Default)]
pub struct TestNodeConfig {
    /// Pre-seeded state directory (`state seed` output, or a stopped node's
    /// sequencer home) to copy into the node's runtime directory before
    /// startup. `None` starts from
    /// the pinned genesis state.
    pub state: Option<PathBuf>,
    /// RPC port selection (default: auto).
    pub port: PortSelection,
    /// Runtime directory override. Default: a fresh directory under
    /// `<project>/.scaffold/test-nodes/`. Must be empty or not exist yet:
    /// `TestNode::start` returns an error for a directory that holds anything,
    /// whatever `preserve_work_dir` is, because the node may delete it.
    pub work_dir: Option<PathBuf>,
    /// Keep the runtime directory on stop/cleanup instead of deleting it.
    pub preserve_work_dir: bool,
    /// Seconds to wait for the node to become healthy during start
    /// (0 → default of [`DEFAULT_TEST_NODE_TIMEOUT_SEC`]).
    pub timeout_sec: u64,
}

/// Optional sequencer block timing overrides for a test node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlockTimingOverrides {
    /// Optional `block_create_timeout` override, in milliseconds.
    /// Must be between [`MIN_BLOCK_TIMING_TIMEOUT_MS`] and
    /// [`MAX_BLOCK_TIMING_TIMEOUT_MS`] when present.
    pub block_create_timeout_ms: Option<u64>,
    /// Optional `retry_pending_blocks_timeout` override, in milliseconds.
    /// Must be between [`MIN_BLOCK_TIMING_TIMEOUT_MS`] and
    /// [`MAX_BLOCK_TIMING_TIMEOUT_MS`] when present.
    pub retry_pending_blocks_timeout_ms: Option<u64>,
}

impl BlockTimingOverrides {
    /// Create an empty override set that preserves all pinned config timing
    /// values.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `block_create_timeout`, in milliseconds.
    #[must_use]
    pub fn with_block_create_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.block_create_timeout_ms = Some(timeout_ms);
        self
    }

    /// Set `retry_pending_blocks_timeout`, in milliseconds.
    #[must_use]
    pub fn with_retry_pending_blocks_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.retry_pending_blocks_timeout_ms = Some(timeout_ms);
        self
    }

    /// Validate all present override values against the accepted millisecond range.
    ///
    /// # Errors
    ///
    /// Returns [`BlockTimingValidationError`] when any present value is outside
    /// [`MIN_BLOCK_TIMING_TIMEOUT_MS`]..=[`MAX_BLOCK_TIMING_TIMEOUT_MS`].
    pub fn validate(self) -> Result<(), BlockTimingValidationError> {
        validate_block_timing_timeout_ms("block_create_timeout_ms", self.block_create_timeout_ms)?;
        validate_block_timing_timeout_ms(
            "retry_pending_blocks_timeout_ms",
            self.retry_pending_blocks_timeout_ms,
        )?;
        Ok(())
    }
}

fn validate_block_timing_timeout_ms(
    name: &'static str,
    timeout_ms: Option<u64>,
) -> Result<(), BlockTimingValidationError> {
    if let Some(timeout_ms) = timeout_ms {
        if !(MIN_BLOCK_TIMING_TIMEOUT_MS..=MAX_BLOCK_TIMING_TIMEOUT_MS).contains(&timeout_ms) {
            return Err(BlockTimingValidationError::new(
                name,
                MIN_BLOCK_TIMING_TIMEOUT_MS,
                MAX_BLOCK_TIMING_TIMEOUT_MS,
            ));
        }
    }
    Ok(())
}

/// Static facts about a running (or started) test node.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestNodeInfo {
    /// JSON-RPC endpoint, e.g. `http://127.0.0.1:39041`.
    pub rpc_url: String,
    /// Sequencer process id.
    pub pid: u32,
    /// Runtime directory owning the node's database, config, and logs.
    pub state_dir: PathBuf,
    /// Patched sequencer config the node was started with.
    pub config_path: PathBuf,
    /// Captured stdout/stderr of the sequencer process.
    pub log_path: PathBuf,
    /// Genesis block id from the node's config.
    pub genesis_block_id: u64,
    /// Block height observed when this info was produced.
    pub block_height: u64,
}

/// Live status of a test node.
#[derive(Clone, Debug, Serialize)]
pub struct TestNodeStatus {
    /// `true` when the process is running and the RPC endpoint answers.
    pub healthy: bool,
    /// Whether the sequencer process is running.
    pub running: bool,
    /// JSON-RPC endpoint the node serves.
    pub rpc_url: String,
    pub pid: u32,
    /// Last block id reported over RPC, when reachable.
    pub block_height: Option<u64>,
    pub state_dir: PathBuf,
    pub log_path: PathBuf,
}

/// Persisted node metadata (`node.json`). Superset of [`TestNodeInfo`] —
/// carries the preserve flag and project root so `stop` from another process
/// honors the caller's cleanup intent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct NodeMeta {
    pub(crate) pid: u32,
    pub(crate) port: u16,
    pub(crate) rpc_url: String,
    pub(crate) state_dir: PathBuf,
    pub(crate) config_path: PathBuf,
    pub(crate) log_path: PathBuf,
    pub(crate) genesis_block_id: u64,
    pub(crate) project_root: PathBuf,
    pub(crate) preserve_work_dir: bool,
}

/// A handle that owns a running test-node sequencer process and its runtime
/// directory.
///
/// Dropping the handle stops the process and removes the runtime directory
/// (unless `preserve_work_dir` was requested or [`TestNode::detach`] was
/// called). Prefer explicit [`TestNode::stop`] in tests so teardown errors
/// are observable.
#[derive(Debug)]
pub struct TestNode {
    meta: NodeMeta,
    /// When `true`, `Drop` stops the process and cleans the runtime dir.
    owned: bool,
}

impl TestNode {
    /// Start an isolated sequencer test node for `project`.
    pub fn start(project: &Project, config: &TestNodeConfig) -> DynResult<Self> {
        Self::start_with_block_timing(project, config, BlockTimingOverrides::default())
    }

    /// Start an isolated sequencer test node with optional block timing
    /// overrides in milliseconds.
    pub fn start_with_block_timing(
        project: &Project,
        config: &TestNodeConfig,
        block_timing: BlockTimingOverrides,
    ) -> DynResult<Self> {
        block_timing.validate()?;
        let prepared = verify_prepared(project)?;
        let timeout_sec = if config.timeout_sec == 0 {
            DEFAULT_TEST_NODE_TIMEOUT_SEC
        } else {
            config.timeout_sec
        };

        let work_dir = match &config.work_dir {
            Some(dir) => {
                fs::create_dir_all(dir)
                    .with_context(|| format!("create work dir {}", dir.display()))?;
                ensure_work_dir_empty(dir)?;
                dir.clone()
            }
            None => allocate_work_dir(&project.root)?,
        };

        let start = StartGuard::new(&work_dir, config.preserve_work_dir);

        // Seed the database before the sequencer first opens it.
        if let Some(state_src) = &config.state {
            seed_state_dir(state_src, &work_dir)?;
        }

        let port = match config.port {
            PortSelection::Auto => pick_unused_port()?,
            PortSelection::Fixed(port) => {
                let addr = format!("127.0.0.1:{port}");
                if port_open(&addr) {
                    bail!(
                        "cannot start test node: port {port} is already in use. \
                         Pass --port 0 to choose a free port automatically."
                    );
                }
                port
            }
        };

        let (config_path, genesis_block_id) = write_node_home(
            &prepared.lez,
            &prepared.sequencer_binary,
            &work_dir,
            block_timing,
        )?;
        let log_path = work_dir.join("sequencer.log");
        let rpc_url = format!("http://127.0.0.1:{port}");

        let mut cmd = Command::new(&prepared.sequencer_binary);
        cmd.current_dir(&work_dir)
            .args(sequencer_start_args(
                &work_dir.join(state::SEED_HOME_DIR),
                port,
            ))
            .env("RUST_LOG", "info")
            .env(
                "RISC0_DEV_MODE",
                if project.config.localnet.risc0_dev_mode {
                    "1"
                } else {
                    "0"
                },
            );
        if std::env::var("RISC0_SERVER_PATH").is_err() {
            if let Some(r0vm) = find_r0vm_path_for_lez(&prepared.lez) {
                cmd.env("RISC0_SERVER_PATH", &r0vm);
            }
        }

        let pid = spawn_to_log(&mut cmd, &log_path)?;

        let meta = NodeMeta {
            pid,
            port,
            rpc_url,
            state_dir: work_dir.clone(),
            config_path,
            log_path,
            genesis_block_id,
            project_root: project.root.clone(),
            preserve_work_dir: config.preserve_work_dir,
        };
        write_node_meta(&meta)?;

        let node = Self { meta, owned: true };
        if let Err(err) = node.wait_healthy(Duration::from_secs(timeout_sec)) {
            // Best-effort teardown; the start error is the interesting one.
            let _ = node.kill_process(Duration::from_secs(5));
            drop(start); // removes the work dir unless preservation was asked
            std::mem::forget(node); // teardown already handled above
            return Err(err);
        }

        start.disarm();
        Ok(node)
    }

    /// Reconnect to a node started earlier (possibly by another process) from
    /// its runtime directory. The returned handle is detached: dropping it
    /// does not stop the node.
    pub fn from_state_dir(state_dir: &Path) -> DynResult<Self> {
        let meta = read_node_meta(state_dir)?;
        Ok(Self { meta, owned: false })
    }

    /// Static facts about the node, refreshing the observed block height.
    pub fn info(&self) -> TestNodeInfo {
        let block_height = rpc_get_last_block_id(&self.meta.rpc_url).unwrap_or(0);
        TestNodeInfo {
            rpc_url: self.meta.rpc_url.clone(),
            pid: self.meta.pid,
            state_dir: self.meta.state_dir.clone(),
            config_path: self.meta.config_path.clone(),
            log_path: self.meta.log_path.clone(),
            genesis_block_id: self.meta.genesis_block_id,
            block_height,
        }
    }

    /// The node's JSON-RPC endpoint.
    pub fn rpc_url(&self) -> &str {
        &self.meta.rpc_url
    }

    /// The node's runtime directory.
    pub fn state_dir(&self) -> &Path {
        &self.meta.state_dir
    }

    /// Live status: process running, RPC reachable, current block height.
    pub fn status(&self) -> TestNodeStatus {
        let running = pid_running(self.meta.pid);
        let block_height = rpc_get_last_block_id(&self.meta.rpc_url).ok();
        TestNodeStatus {
            healthy: running && block_height.is_some(),
            running,
            rpc_url: self.meta.rpc_url.clone(),
            pid: self.meta.pid,
            block_height,
            state_dir: self.meta.state_dir.clone(),
            log_path: self.meta.log_path.clone(),
        }
    }

    /// Block until the node answers RPC (or fail with a diagnostic carrying
    /// the log tail).
    pub fn wait_healthy(&self, timeout: Duration) -> DynResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if !pid_running(self.meta.pid) {
                bail!(
                    "test node exited before becoming ready (pid={})\nlast logs:\n{}",
                    self.meta.pid,
                    log_tail(&self.meta.log_path, 60)
                );
            }
            match rpc_get_last_block_id(&self.meta.rpc_url) {
                Ok(_) => return Ok(()),
                Err(RpcReachabilityError::Connectivity(_)) => {}
                // The server is up but answered oddly (e.g. still
                // initializing); keep polling until the deadline.
                Err(_) => {}
            }
            if Instant::now() >= deadline {
                bail!(
                    "test node did not become healthy within {}s (pid={}, rpc={})\nlast logs:\n{}",
                    timeout.as_secs(),
                    self.meta.pid,
                    self.meta.rpc_url,
                    log_tail(&self.meta.log_path, 60)
                );
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// Stop the node and remove its runtime directory (unless the node was
    /// started with `preserve_work_dir`). Consumes the handle.
    pub fn stop(mut self) -> DynResult<()> {
        self.owned = false; // teardown handled here; Drop must not repeat it
        stop_node_at(&self.meta, None)
    }

    /// Detach the handle: the node keeps running after the handle is dropped.
    pub fn detach(mut self) -> TestNodeInfo {
        self.owned = false;
        self.info()
    }

    fn kill_process(&self, wait: Duration) -> DynResult<()> {
        terminate_pid(self.meta.pid, wait)
    }
}

impl Drop for TestNode {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        let _ = terminate_pid(self.meta.pid, Duration::from_secs(5));
        if !self.meta.preserve_work_dir {
            let _ = fs::remove_dir_all(&self.meta.state_dir);
        }
    }
}

/// Prerequisites a node start needs: the LEZ checkout (for the sequencer
/// config template and r0vm pinning) and the built sequencer binary.
struct StartPrereqs {
    lez: PathBuf,
    sequencer_binary: PathBuf,
}

fn verify_prepared(project: &Project) -> DynResult<StartPrereqs> {
    let lez = resolve_repo_path(project, &project.config.lez, "lez")?;
    let sequencer_binary = lez.join(SEQUENCER_BIN_REL_PATH);
    if !sequencer_binary.exists() {
        bail!(
            "missing standalone sequencer binary at {}.\n\
             Next step: run `lgs test-node prepare` (or `lgs setup`) to build it.",
            sequencer_binary.display()
        );
    }
    Ok(StartPrereqs {
        lez,
        sequencer_binary,
    })
}

/// Start a node, export its connection details to `command`'s environment,
/// forward the child's exit status, and stop the node when the child exits.
///
/// Exported environment: `LGS_TEST_NODE_RPC_URL`, `LGS_TEST_NODE_PORT`,
/// `LGS_TEST_NODE_PID`, `LGS_TEST_NODE_STATE_DIR`, `LGS_TEST_NODE_CONFIG_PATH`,
/// `LGS_TEST_NODE_LOG_PATH`, `LGS_TEST_NODE_GENESIS_BLOCK_ID`.
pub fn run_with_test_node(
    project: &Project,
    config: &TestNodeConfig,
    command: &[String],
) -> DynResult<std::process::ExitStatus> {
    run_with_test_node_with_block_timing(project, config, BlockTimingOverrides::default(), command)
}

/// Start a node with optional block timing overrides, export its connection
/// details to `command`'s environment, forward the child's exit status, and
/// stop the node when the child exits.
pub fn run_with_test_node_with_block_timing(
    project: &Project,
    config: &TestNodeConfig,
    block_timing: BlockTimingOverrides,
    command: &[String],
) -> DynResult<std::process::ExitStatus> {
    let Some((program, args)) = command.split_first() else {
        bail!("test-node run requires a command after `--`");
    };

    let node = TestNode::start_with_block_timing(project, config, block_timing)?;
    let info = node.info();

    let status = Command::new(program)
        .args(args)
        .env("LGS_TEST_NODE_RPC_URL", &info.rpc_url)
        .env("LGS_TEST_NODE_PORT", node.meta.port.to_string())
        .env("LGS_TEST_NODE_PID", info.pid.to_string())
        .env("LGS_TEST_NODE_STATE_DIR", &info.state_dir)
        .env("LGS_TEST_NODE_CONFIG_PATH", &info.config_path)
        .env("LGS_TEST_NODE_LOG_PATH", &info.log_path)
        .env(
            "LGS_TEST_NODE_GENESIS_BLOCK_ID",
            info.genesis_block_id.to_string(),
        )
        .status()
        .with_context(|| format!("failed to spawn `{program}`"));

    let stop_result = node.stop();
    let status = status?;
    stop_result?;
    Ok(status)
}

/// Resolve a `--node` selector to a runtime directory: an existing directory
/// path is used as-is; otherwise it is treated as a node id under the
/// project's `.scaffold/test-nodes/`.
pub fn resolve_node_dir(project_root: &Path, selector: &str) -> DynResult<PathBuf> {
    let as_path = PathBuf::from(selector);
    if as_path.is_dir() {
        return Ok(as_path);
    }
    let candidate = project_root.join(TEST_NODES_REL_DIR).join(selector);
    if candidate.is_dir() {
        return Ok(candidate);
    }
    bail!(
        "unknown test node `{selector}`: not a directory and {} does not exist",
        candidate.display()
    )
}

/// Stop the node whose runtime directory is `state_dir`. `preserve_override`
/// forces keeping/removing the directory regardless of what the node was
/// started with.
pub fn stop_node_in_dir(state_dir: &Path, preserve_override: Option<bool>) -> DynResult<()> {
    let meta = read_node_meta(state_dir)?;
    stop_node_at(&meta, preserve_override)
}

fn stop_node_at(meta: &NodeMeta, preserve_override: Option<bool>) -> DynResult<()> {
    terminate_pid(meta.pid, Duration::from_secs(10))?;
    let preserve = preserve_override.unwrap_or(meta.preserve_work_dir);
    if !preserve {
        fs::remove_dir_all(&meta.state_dir).with_context(|| {
            format!(
                "failed to remove test-node runtime dir {}",
                meta.state_dir.display()
            )
        })?;
    }
    Ok(())
}

/// TERM the pid, wait for exit, escalate to KILL after half the deadline.
/// A pid that is already gone is success (idempotent stop).
fn terminate_pid(pid: u32, wait: Duration) -> DynResult<()> {
    if !pid_running(pid) {
        return Ok(());
    }
    let _ = Command::new("kill").arg(pid.to_string()).status();
    let half = wait / 2;
    if wait_for_pid_exit(pid, half) {
        return Ok(());
    }
    let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
    if wait_for_pid_exit(pid, half) {
        return Ok(());
    }
    bail!("test node process {pid} did not exit after TERM and KILL");
}

/// Bind port 0 to learn a free port, then release it. There is a small race
/// window before the sequencer rebinds; callers get a clear port-in-use error
/// if it is lost.
fn pick_unused_port() -> DynResult<u16> {
    let listener =
        TcpListener::bind("127.0.0.1:0").context("failed to probe for an unused port")?;
    let port = listener
        .local_addr()
        .context("failed to read probed port")?
        .port();
    Ok(port)
}

/// Allocate a fresh runtime directory under `.scaffold/test-nodes/`.
fn allocate_work_dir(project_root: &Path) -> DynResult<PathBuf> {
    let base = project_root.join(TEST_NODES_REL_DIR);
    fs::create_dir_all(&base).with_context(|| format!("create {}", base.display()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let pid = std::process::id();
    for attempt in 0u32..100 {
        let id = format!("tn-{}-{:05}-{attempt:02}", now.as_secs(), pid % 100_000);
        let dir = base.join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("create node dir {}", dir.display()))
            }
        }
    }
    bail!(
        "could not allocate a unique test-node directory under {}",
        base.display()
    )
}

/// A caller-supplied work dir must be empty: the node deletes it on a failed start
/// and on stop (unless `preserve_work_dir`), so it must not hold anything else.
fn ensure_work_dir_empty(dir: &Path) -> DynResult<()> {
    if dir.join(NODE_META_FILE).exists() {
        bail!(
            "work dir {} already contains a test node (found {}). \
             Stop it first or pass a fresh directory.",
            dir.display(),
            NODE_META_FILE
        );
    }
    let mut entries =
        fs::read_dir(dir).with_context(|| format!("read work dir {}", dir.display()))?;
    if let Some(entry) = entries.next() {
        let entry = entry.with_context(|| format!("read work dir {}", dir.display()))?;
        bail!(
            "work dir {} is not empty (found {}). The node takes over its work dir and \
             may delete it, so pass an empty or new directory.",
            dir.display(),
            entry.file_name().to_string_lossy()
        );
    }
    Ok(())
}

/// Materialise a caller-provided state into the node work dir before the
/// sequencer first opens it. Accepts:
/// - a directory holding a stopped node's sequencer home (or `home/`):
///   copied verbatim — the node resumes from that exact state;
/// - a `state seed`-produced directory containing `seed.json`: the seed is
///   copied and later written into the node's genesis, so the node starts
///   from exactly those balances and nothing else.
fn seed_state_dir(state_src: &Path, work_dir: &Path) -> DynResult<()> {
    if !state_src.is_dir() {
        bail!("state directory not found at {}", state_src.display());
    }
    if let Some(home) = state::find_home(state_src) {
        let dest = work_dir.join(state::SEED_HOME_DIR);
        return copy_dir_recursive(&home, &dest).with_context(|| {
            format!(
                "failed to seed state from {} into {}",
                home.display(),
                dest.display()
            )
        });
    }
    let seed_file = state_src.join(state::SEED_FILE);
    if seed_file.exists() {
        // Validate now so a malformed seed fails before the node spawns.
        state::load_seed_from_state_dir(state_src)?;
        fs::copy(&seed_file, work_dir.join(state::SEED_FILE))
            .with_context(|| format!("failed to copy seed file from {}", seed_file.display()))?;
        return Ok(());
    }
    bail!(
        "{} is neither a sequencer home ({}/) nor a seeded state directory ({}). Produce one \
         with `lgs test-node state seed`, or start a node with --preserve-work-dir and pass its \
         work dir.",
        state_src.display(),
        state::SEED_HOME_DIR,
        state::SEED_FILE
    )
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> DynResult<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Block id the LEZ sequencer gives its genesis block.
const GENESIS_BLOCK_ID: u64 = 1;

/// Set up the node's sequencer home under `work_dir` (unless a seeded home
/// was copied there): LEZ's local network config with the block timing
/// overrides and, for a genesis seed, the seeded accounts in place of the
/// config's own. Returns the home's config path and the genesis block id.
fn write_node_home(
    lez: &Path,
    sequencer_binary: &Path,
    work_dir: &Path,
    block_timing: BlockTimingOverrides,
) -> DynResult<(PathBuf, u64)> {
    let home = work_dir.join(state::SEED_HOME_DIR);
    let mut config = localnet_network_config(lez)?;
    let obj = config
        .as_object_mut()
        .ok_or_else(|| anyhow!("LEZ network config is not a JSON object"))?;
    if let Some(timeout_ms) = block_timing.block_create_timeout_ms {
        obj.insert(
            "block_create_timeout".to_string(),
            Value::String(format!("{timeout_ms}ms")),
        );
    }
    if let Some(timeout_ms) = block_timing.retry_pending_blocks_timeout_ms {
        obj.insert(
            "retry_pending_blocks_timeout".to_string(),
            Value::String(format!("{timeout_ms}ms")),
        );
    }
    if let Some(snapshot) = state::load_seed_from_state_dir(work_dir)? {
        snapshot.apply_to_config(obj)?;
    }
    ensure_sequencer_home(sequencer_binary, &home, &config)?;
    Ok((
        home.join(crate::lez::SEQUENCER_HOME_CONFIG_FILE),
        GENESIS_BLOCK_ID,
    ))
}

fn write_node_meta(meta: &NodeMeta) -> DynResult<()> {
    let path = meta.state_dir.join(NODE_META_FILE);
    let text = serde_json::to_string_pretty(meta).context("serialize node metadata")?;
    fs::write(&path, format!("{text}\n"))
        .with_context(|| format!("failed to write {}", path.display()))
}

pub(crate) fn read_node_meta(state_dir: &Path) -> DynResult<NodeMeta> {
    let path = state_dir.join(NODE_META_FILE);
    if !path.exists() {
        bail!(
            "{} is not a test-node runtime directory (missing {})",
            state_dir.display(),
            NODE_META_FILE
        );
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("failed to parse node metadata at {}", path.display()))
}

fn log_tail(log_path: &Path, tail: usize) -> String {
    let Ok(content) = fs::read_to_string(log_path) else {
        return format!("<log file missing: {}>", log_path.display());
    };
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return "<no log output yet>".to_string();
    }
    let start = lines.len().saturating_sub(tail);
    lines[start..].join("\n")
}

/// Removes the work dir on early start failure (unless preservation was
/// requested); disarmed once the node is healthy.
struct StartGuard {
    dir: PathBuf,
    preserve: bool,
    armed: std::cell::Cell<bool>,
}

impl StartGuard {
    fn new(dir: &Path, preserve: bool) -> Self {
        Self {
            dir: dir.to_path_buf(),
            preserve,
            armed: std::cell::Cell::new(true),
        }
    }

    fn disarm(&self) {
        self.armed.set(false);
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if self.armed.get() && !self.preserve {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

// ─── cross-process run slots (--serial / --parallel) ────────────────────────

/// Guard for one concurrency slot acquired via `acquire_run_slot`.
///
/// The slot is an advisory lock (`flock`) on its slot file. It is released
/// when the guard drops and, because the kernel owns the lock, also when the
/// process dies. The file itself stays: its presence means nothing.
pub struct RunSlot {
    _file: fs::File,
}

/// Cap concurrent test-node creation across processes by locking one of
/// `max_parallel` slot files under the cache root. `--serial` is
/// `max_parallel == 1`.
///
/// Who holds a slot is decided by the lock alone. An earlier version decided
/// it by the file's presence and the pid written into it, which could not be
/// made atomic: the file existed for a moment before its pid did, a second
/// process read that as a stale slot, removed it and took it as well, so
/// runs started together could exceed the cap.
pub fn acquire_run_slot(cache_root: &Path, max_parallel: usize) -> DynResult<RunSlot> {
    use std::io::Write;
    use std::os::unix::io::AsRawFd;

    let slots_dir = cache_root.join("test-node-slots");
    fs::create_dir_all(&slots_dir)
        .with_context(|| format!("create slot dir {}", slots_dir.display()))?;
    let my_pid = std::process::id().to_string();

    loop {
        for slot in 0..max_parallel {
            let path = slots_dir.join(format!("slot-{slot}.lock"));
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .with_context(|| format!("open slot {}", path.display()))?;
            // SAFETY: `flock` on a descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                // The owner's pid, for a person looking at the directory.
                // Nothing reads it back.
                let _ = file.set_len(0);
                let _ = file.write_all(my_pid.as_bytes());
                return Ok(RunSlot { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if !matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) {
                return Err(err).with_context(|| format!("acquire slot {}", path.display()));
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use std::os::unix::fs::PermissionsExt;

    use tempfile::tempdir;

    use super::*;

    /// A LEZ checkout with just the network config, and a fake
    /// `sequencer_service` whose `setup <home> --config <file> …` copies the
    /// config into the home, as the real one does.
    fn fake_lez_and_sequencer(root: &Path) -> (PathBuf, PathBuf) {
        let lez = root.join("lez");
        let net = lez.join(crate::lez::SEQUENCER_NETWORK_CONFIG_REL_PATH);
        fs::create_dir_all(net.parent().unwrap()).unwrap();
        fs::write(
            &net,
            r#"{"block_create_timeout":"15s","genesis":{"salt":"11","actions":[{"supply_account":{"recipient":{"identified":{"key":"00aa"}},"balance":1}}]}}"#,
        )
        .unwrap();
        let bin = root.join("sequencer_service");
        fs::write(
            &bin,
            "#!/bin/sh\nmkdir -p \"$2\" && cp \"$4\" \"$2/sequencer_config.json\"\n",
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        (lez, bin)
    }

    #[test]
    fn write_node_home_applies_block_timing_and_seed() {
        let temp = tempdir().unwrap();
        let (lez, bin) = fake_lez_and_sequencer(temp.path());
        let work = temp.path().join("node");
        fs::create_dir_all(&work).unwrap();
        fs::write(
            work.join(state::SEED_FILE),
            serde_json::json!({
                "format": state::STATE_SNAPSHOT_FORMAT,
                "public_accounts": [{
                    "key": "00346980052d24464b9669f2bd0cdec4d441c3ff3b358ffcc9477a5247a096f84c",
                    "balance": 9
                }]
            })
            .to_string(),
        )
        .unwrap();
        let timing = BlockTimingOverrides::new().with_block_create_timeout_ms(250);
        let (config_path, genesis) = write_node_home(&lez, &bin, &work, timing).unwrap();
        assert_eq!(genesis, GENESIS_BLOCK_ID);
        assert_eq!(config_path, work.join("home/sequencer_config.json"));
        let cfg: Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(cfg["block_create_timeout"], "250ms");
        let actions = cfg["genesis"]["actions"].as_array().unwrap();
        assert_eq!(
            actions.len(),
            1,
            "seed replaces the sample supply: {actions:?}"
        );
        assert_eq!(actions[0]["supply_account"]["balance"], 9);
    }

    #[test]
    fn seed_state_dir_copies_a_sequencer_home() {
        let temp = tempdir().unwrap();
        let src = temp.path().join("old-node");
        fs::create_dir_all(src.join("home/db")).unwrap();
        fs::write(src.join("home/sequencer_config.json"), "{}").unwrap();
        fs::write(src.join("home/db/CURRENT"), "x").unwrap();
        let work = temp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        seed_state_dir(&src, &work).unwrap();
        assert!(work.join("home/db/CURRENT").is_file());
    }

    #[test]
    fn block_timing_overrides_reject_out_of_range_values() {
        let zero_err = BlockTimingOverrides {
            block_create_timeout_ms: Some(0),
            retry_pending_blocks_timeout_ms: None,
        }
        .validate()
        .unwrap_err();
        assert!(
            zero_err.to_string().contains("block_create_timeout_ms"),
            "{zero_err}"
        );

        let too_large_err = BlockTimingOverrides {
            block_create_timeout_ms: None,
            retry_pending_blocks_timeout_ms: Some(MAX_BLOCK_TIMING_TIMEOUT_MS + 1),
        }
        .validate()
        .unwrap_err();
        assert!(
            too_large_err
                .to_string()
                .contains("retry_pending_blocks_timeout_ms"),
            "{too_large_err}"
        );
    }

    #[test]
    fn node_meta_round_trips_through_state_dir() {
        let temp = tempdir().unwrap();
        let meta = NodeMeta {
            pid: 4242,
            port: 39000,
            rpc_url: "http://127.0.0.1:39000".to_string(),
            state_dir: temp.path().to_path_buf(),
            config_path: temp.path().join("sequencer_config.json"),
            log_path: temp.path().join("sequencer.log"),
            genesis_block_id: 1,
            project_root: temp.path().join("project"),
            preserve_work_dir: true,
        };
        write_node_meta(&meta).unwrap();

        let loaded = read_node_meta(temp.path()).unwrap();
        assert_eq!(loaded.pid, 4242);
        assert_eq!(loaded.port, 39000);
        assert_eq!(loaded.rpc_url, "http://127.0.0.1:39000");
        assert!(loaded.preserve_work_dir);
    }

    #[test]
    fn read_node_meta_rejects_non_node_dir() {
        let temp = tempdir().unwrap();
        let err = read_node_meta(temp.path()).unwrap_err();
        assert!(err.to_string().contains("node.json"), "{err}");
    }

    #[test]
    fn resolve_node_dir_accepts_path_and_id() {
        let temp = tempdir().unwrap();
        let project_root = temp.path();
        let nodes = project_root.join(TEST_NODES_REL_DIR);
        let node_dir = nodes.join("tn-test-1");
        fs::create_dir_all(&node_dir).unwrap();

        let by_id = resolve_node_dir(project_root, "tn-test-1").unwrap();
        assert_eq!(by_id, node_dir);

        let by_path = resolve_node_dir(project_root, node_dir.to_str().unwrap()).unwrap();
        assert_eq!(by_path, node_dir);

        let err = resolve_node_dir(project_root, "tn-missing").unwrap_err();
        assert!(err.to_string().contains("tn-missing"), "{err}");
    }

    #[test]
    fn allocate_work_dir_creates_unique_dirs() {
        let temp = tempdir().unwrap();
        let a = allocate_work_dir(temp.path()).unwrap();
        let b = allocate_work_dir(temp.path()).unwrap();
        assert_ne!(a, b);
        assert!(a.is_dir());
        assert!(b.is_dir());
        assert!(a.starts_with(temp.path().join(TEST_NODES_REL_DIR)));
    }

    #[test]
    fn seed_state_dir_rejects_missing_source() {
        let temp = tempdir().unwrap();
        let work = temp.path().join("node");
        fs::create_dir_all(&work).unwrap();
        let err = seed_state_dir(&temp.path().join("nope"), &work).unwrap_err();
        assert!(err.to_string().contains("state directory"), "{err}");
    }

    #[test]
    fn run_slot_ignores_leftover_files_and_is_released_on_drop() {
        let temp = tempdir().unwrap();

        // A slot file left by a process that is gone holds nothing: only the
        // lock counts.
        let slots = temp.path().join("test-node-slots");
        fs::create_dir_all(&slots).unwrap();
        fs::write(slots.join("slot-0.lock"), "999999999").unwrap();
        let slot = acquire_run_slot(temp.path(), 1).unwrap();
        let content = fs::read_to_string(slots.join("slot-0.lock")).unwrap();
        assert_eq!(content, std::process::id().to_string());

        // Releasing the guard frees the slot for the next acquire.
        drop(slot);
        let _slot2 = acquire_run_slot(temp.path(), 1).unwrap();
    }

    #[test]
    fn run_slot_blocks_while_held() {
        use std::sync::mpsc;

        let temp = tempdir().unwrap();
        let held = acquire_run_slot(temp.path(), 1).unwrap();
        let (tx, rx) = mpsc::channel();
        let root = temp.path().to_path_buf();
        let waiter = thread::spawn(move || {
            let slot = acquire_run_slot(&root, 1).unwrap();
            tx.send(()).unwrap();
            drop(slot);
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(700)).is_err(),
            "a second acquire got the only slot while it was held"
        );
        drop(held);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the waiter gets the slot once it is released");
        waiter.join().unwrap();
    }

    #[test]
    fn run_slots_never_exceed_the_cap_under_contention() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        // Acquirers that start in the same instant are where a
        // presence-and-pid slot file double-booked: each could see the
        // other's file before its pid was written, and take it for stale.
        const CAP: usize = 1;
        const WORKERS: usize = 8;
        for round in 0..4 {
            let temp = tempdir().unwrap();
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let start = Arc::new(Barrier::new(WORKERS));
            let workers: Vec<_> = (0..WORKERS)
                .map(|_| {
                    let root = temp.path().to_path_buf();
                    let (active, peak, start) = (active.clone(), peak.clone(), start.clone());
                    thread::spawn(move || {
                        start.wait();
                        let slot = acquire_run_slot(&root, CAP).unwrap();
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(2));
                        active.fetch_sub(1, Ordering::SeqCst);
                        drop(slot);
                    })
                })
                .collect();
            for w in workers {
                w.join().unwrap();
            }
            let peak = peak.load(Ordering::SeqCst);
            assert!(
                peak <= CAP,
                "round {round}: {peak} slots were held at once with a cap of {CAP}"
            );
        }
    }

    #[test]
    fn ensure_work_dir_empty_rejects_existing_node() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join(NODE_META_FILE), "{}").unwrap();
        let err = ensure_work_dir_empty(temp.path()).unwrap_err();
        assert!(err.to_string().contains("already contains"), "{err}");
    }

    #[test]
    fn ensure_work_dir_empty_rejects_a_dir_with_other_files() {
        let temp = tempdir().unwrap();
        let file = temp.path().join("important.json");
        fs::write(&file, "{}").unwrap();
        let err = ensure_work_dir_empty(temp.path()).unwrap_err();
        assert!(err.to_string().contains("is not empty"), "{err}");
        assert!(err.to_string().contains("found important.json"), "{err}");
        assert!(file.exists());

        let nested = tempdir().unwrap();
        fs::create_dir(nested.path().join("fixtures")).unwrap();
        let err = ensure_work_dir_empty(nested.path()).unwrap_err();
        assert!(err.to_string().contains("is not empty"), "{err}");

        // A dotfile alone: `ls` shows the dir as empty, so the message names it.
        let hidden = tempdir().unwrap();
        fs::write(hidden.path().join(".gitkeep"), "").unwrap();
        let err = ensure_work_dir_empty(hidden.path()).unwrap_err();
        assert!(err.to_string().contains("found .gitkeep"), "{err}");
    }

    #[test]
    fn ensure_work_dir_empty_accepts_an_empty_dir() {
        let temp = tempdir().unwrap();
        ensure_work_dir_empty(temp.path()).unwrap();
        let fresh = temp.path().join("new-work-dir");
        fs::create_dir_all(&fresh).unwrap();
        ensure_work_dir_empty(&fresh).unwrap();
    }
}
