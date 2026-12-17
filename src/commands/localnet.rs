use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};

use crate::constants::SEQUENCER_BIN_REL_PATH;
use crate::error::{LocalnetError, ResetError};
use crate::lez::{ensure_sequencer_home, localnet_network_config, sequencer_start_args};
use crate::model::{
    LocalnetLogsReport, LocalnetOwnership, LocalnetState, LocalnetStatusReport, Project,
};
use crate::process::{
    command_echo_enabled, listener_pid, pid_alive, pid_command, pid_running, port_open,
    spawn_to_log, wait_for_pid_exit,
};
use crate::project::{ensure_dir_exists, find_project_root, load_project, resolve_repo_path};
use crate::state::{read_localnet_state, write_localnet_state};
use crate::DynResult;

use super::wallet_support::{rpc_get_last_block_id, wallet_state_path, RpcReachabilityError};

#[derive(Debug, Clone, Copy)]
pub(crate) enum LocalnetAction {
    Start {
        timeout_sec: u64,
    },
    Stop,
    Status {
        json: bool,
    },
    Logs {
        tail: usize,
        json: bool,
    },
    Reset {
        dry_run: bool,
        yes: bool,
        reset_wallet: bool,
        verify_timeout_sec: u64,
    },
}

pub(crate) fn cmd_localnet(action: LocalnetAction) -> DynResult<()> {
    match action {
        LocalnetAction::Stop => {
            let cwd = env::current_dir()?;
            if find_project_root(cwd).is_some() {
                let project = load_project()?;
                cmd_localnet_in_project(&project, action)
            } else {
                cmd_localnet_stop_outside_project()
            }
        }
        _ => {
            let project = load_project()?;
            cmd_localnet_in_project(&project, action)
        }
    }
}

pub(crate) fn build_localnet_status_for_project(project: &Project) -> LocalnetStatusReport {
    let state_path = project.root.join(".scaffold/state/localnet.state");
    let log_path = project.root.join(".scaffold/logs/sequencer.log");
    build_status_report(
        &state_path,
        &log_path,
        &format!("127.0.0.1:{}", project.config.localnet.port),
        project.config.localnet.port,
    )
}

/// Project-derived paths and addresses every localnet operation needs.
pub(crate) struct LocalnetContext {
    pub(crate) lez: PathBuf,
    /// The sequencer home: config, keys and chain database.
    pub(crate) home: PathBuf,
    pub(crate) state_path: PathBuf,
    pub(crate) log_path: PathBuf,
    pub(crate) localnet_addr: String,
    pub(crate) localnet_port: u16,
    pub(crate) risc0_dev_mode: bool,
}

pub(crate) fn localnet_context(project: &Project) -> DynResult<LocalnetContext> {
    let localnet_port = project.config.localnet.port;
    let logs_dir = project.root.join(".scaffold/logs");
    fs::create_dir_all(&logs_dir)?;
    Ok(LocalnetContext {
        lez: resolve_repo_path(project, &project.config.lez, "lez")?,
        home: sequencer_home(project),
        state_path: project.root.join(".scaffold/state/localnet.state"),
        log_path: logs_dir.join("sequencer.log"),
        localnet_addr: format!("127.0.0.1:{localnet_port}"),
        localnet_port,
        risc0_dev_mode: project.config.localnet.risc0_dev_mode,
    })
}

/// The project's sequencer home (config, keys, chain database). Inside the
/// project, so two projects never share a chain and `reset` wipes only this
/// project's.
pub(crate) fn sequencer_home(project: &Project) -> PathBuf {
    project.root.join(".scaffold/localnet/home")
}

/// Result of a localnet start, exposed through the public API.
#[derive(Clone, Debug)]
pub(crate) struct LocalnetStartOutcome {
    pub(crate) pid: u32,
    /// `true` when a tracked sequencer was already running and was reused
    /// instead of spawning a new process.
    pub(crate) reused: bool,
    pub(crate) rpc_url: String,
    pub(crate) state_path: PathBuf,
    pub(crate) log_path: PathBuf,
}

/// Result of a localnet stop, exposed through the public API.
#[derive(Clone, Debug)]
pub enum LocalnetStopOutcome {
    /// The tracked sequencer was sent TERM and exited.
    Stopped { pid: u32 },
    /// State tracked a pid that is no longer running; the stale state file
    /// was removed.
    ClearedStaleState { pid: u32 },
    /// An unmanaged process is listening on the localnet port; it was left
    /// alone.
    ForeignListener { addr: String, pid: Option<u32> },
    /// Nothing tracked and nothing listening.
    NotRunning,
}

/// Start (or reuse) the project's localnet sequencer. Non-printing core used
/// by both the CLI command and the public API.
pub(crate) fn localnet_start_for_project(
    project: &Project,
    timeout_sec: u64,
) -> DynResult<LocalnetStartOutcome> {
    let ctx = localnet_context(project)?;
    let (pid, reused) = start_localnet(&ctx, timeout_sec)?;
    Ok(LocalnetStartOutcome {
        pid,
        reused,
        rpc_url: format!("http://{}", ctx.localnet_addr),
        state_path: ctx.state_path,
        log_path: ctx.log_path,
    })
}

/// Stop the project's localnet sequencer. Non-printing core used by both the
/// CLI command and the public API.
pub(crate) fn localnet_stop_for_project(project: &Project) -> DynResult<LocalnetStopOutcome> {
    let ctx = localnet_context(project)?;
    stop_localnet(&ctx.state_path, ctx.localnet_port)
}

/// Build the logs report for the public API / `--json` output.
pub(crate) fn localnet_logs_for_project(
    project: &Project,
    tail: usize,
) -> DynResult<LocalnetLogsReport> {
    let log_path = project.root.join(".scaffold/logs/sequencer.log");
    build_logs_report(&log_path, tail)
}

/// Reset the project's localnet (stop, wipe chain DB, restart, verify block
/// production). Used by the public API; always operates non-interactively.
pub(crate) fn localnet_reset_for_project(
    project: &Project,
    reset_wallet: bool,
    verify_timeout_sec: u64,
) -> DynResult<()> {
    cmd_localnet_reset(
        project,
        ResetOptions {
            dry_run: false,
            yes: true,
            reset_wallet,
            verify_timeout_sec,
        },
    )
}

fn cmd_localnet_in_project(project: &Project, action: LocalnetAction) -> DynResult<()> {
    let ctx = localnet_context(project)?;

    match action {
        LocalnetAction::Start { timeout_sec } => {
            let (pid, _) = start_localnet(&ctx, timeout_sec)?;
            println!("localnet ready (sequencer pid={pid})");
            Ok(())
        }
        LocalnetAction::Stop => {
            let outcome = stop_localnet(&ctx.state_path, ctx.localnet_port)?;
            print_stop_outcome(&outcome, &ctx.localnet_addr);
            Ok(())
        }
        LocalnetAction::Status { json } => cmd_localnet_status(
            &ctx.state_path,
            &ctx.log_path,
            json,
            &ctx.localnet_addr,
            ctx.localnet_port,
        ),
        LocalnetAction::Logs { tail, json } => cmd_localnet_logs(&ctx.log_path, tail, json),
        LocalnetAction::Reset {
            dry_run,
            yes,
            reset_wallet,
            verify_timeout_sec,
        } => cmd_localnet_reset(
            project,
            ResetOptions {
                dry_run,
                yes,
                reset_wallet,
                verify_timeout_sec,
            },
        ),
    }
}

fn cmd_localnet_stop_outside_project() -> DynResult<()> {
    let default_addr = "127.0.0.1:3040";
    let default_port: u16 = 3040;
    if !port_open(default_addr) {
        println!("localnet not running (no listener on {default_addr})");
        return Ok(());
    }

    let listener_pid = listener_pid(default_port);
    let pid_text = listener_pid
        .map(|pid| pid.to_string())
        .unwrap_or_else(|| "unknown".to_string());

    println!("listener detected on {default_addr} (pid={pid_text})");
    println!(
        "This command is running outside a logos-scaffold project; it will not stop unmanaged processes automatically."
    );
    println!(
        "This may be a sequencer started from another project and may not match your current workspace."
    );

    if let Some(pid) = listener_pid {
        if let Some(command) = pid_command(pid) {
            println!("listener process: {command}");
        }
        println!("Try: kill {pid}");
    } else {
        println!("Try: lsof -nP -iTCP:{default_port} -sTCP:LISTEN");
    }

    Ok(())
}

/// Spawn (or reuse) the sequencer and wait for readiness. Returns
/// `(pid, reused)`; does not print success lines so the public API stays
/// quiet — callers print their own confirmation.
fn start_localnet(ctx: &LocalnetContext, timeout_sec: u64) -> DynResult<(u32, bool)> {
    let LocalnetContext {
        lez,
        home,
        state_path,
        log_path,
        localnet_addr,
        localnet_port,
        risc0_dev_mode,
    } = ctx;
    let (localnet_port, risc0_dev_mode) = (*localnet_port, *risc0_dev_mode);
    ensure_dir_exists(lez, "lez")?;
    let sequencer_bin = lez.join(SEQUENCER_BIN_REL_PATH);
    if !sequencer_bin.exists() {
        return Err(LocalnetError::MissingSequencerBinary {
            path: sequencer_bin.display().to_string(),
        }
        .into());
    }

    let mut state = read_localnet_state(state_path).unwrap_or_default();
    if let Some(pid) = state.sequencer_pid {
        if pid_running(pid) {
            wait_for_readiness(pid, timeout_sec, log_path, localnet_addr)?;
            return Ok((pid, true));
        }

        if state_path.exists() {
            fs::remove_file(state_path)?;
        }
        state = LocalnetState::default();
    }

    let existing_listener_pid = listener_pid(localnet_port);
    if port_open(localnet_addr) {
        let mut message = match existing_listener_pid {
            Some(pid) => {
                format!("cannot start localnet: port {localnet_port} is already in use (pid={pid})")
            }
            None => format!(
                "cannot start localnet: port {localnet_port} is already in use (pid=unknown)"
            ),
        };
        message.push_str(
            "\nThis may be a sequencer started from another project and may not work with the current project.",
        );
        message.push_str("\nStop that process and retry `logos-scaffold localnet start`.");
        if let Some(pid) = existing_listener_pid {
            message.push_str(&format!("\nTry: kill {pid}"));
        }
        bail!("{message}");
    }

    // First start (or first after a reset): create the home from LEZ's
    // local network config, whose genesis funds the dev account `wallet
    // topup` spends from.
    ensure_sequencer_home(&sequencer_bin, home, &localnet_network_config(lez)?)?;

    let mut sequencer_cmd = Command::new(&sequencer_bin);
    sequencer_cmd
        .args(sequencer_start_args(home, localnet_port))
        .env("RUST_LOG", "info")
        .env("RISC0_DEV_MODE", if risc0_dev_mode { "1" } else { "0" });

    // Auto-detect r0vm path from rzup installation if RISC0_SERVER_PATH is not set.
    // rzup installs r0vm under <rzup home>/extensions/<version>/r0vm (see
    // `rzup_home`) but does not add it to PATH. The sequencer needs
    // RISC0_SERVER_PATH to locate it. We derive the exact risc0-zkvm version
    // from the LEZ Cargo.lock so we never hand the sequencer a mismatched r0vm
    // binary.
    if std::env::var("RISC0_SERVER_PATH").is_err() {
        match expected_r0vm_path_for_lez(lez) {
            Some(r0vm_path) if r0vm_path.exists() => {
                sequencer_cmd.env("RISC0_SERVER_PATH", &r0vm_path);
            }
            Some(r0vm_path) => eprintln!(
                "warning: RISC0_SERVER_PATH is not set and r0vm for the LEZ-pinned risc0 \
                 version was not found at {}. If transaction execution fails, install that \
                 version with rzup or set RISC0_SERVER_PATH to its r0vm binary.",
                r0vm_path.display()
            ),
            None => eprintln!(
                "warning: RISC0_SERVER_PATH is not set and the r0vm for the LEZ-pinned risc0 \
                 version could not be located. If transaction execution fails, set \
                 RISC0_SERVER_PATH to the r0vm binary installed by rzup."
            ),
        }
    }

    let sequencer_pid = spawn_to_log(&mut sequencer_cmd, log_path)?;

    state.sequencer_pid = Some(sequencer_pid);
    write_localnet_state(state_path, &state)?;

    if let Err(err) = wait_for_readiness(sequencer_pid, timeout_sec, log_path, localnet_addr) {
        if pid_alive(sequencer_pid) {
            let _ = Command::new("kill").arg(sequencer_pid.to_string()).status();
        }
        if state_path.exists() {
            let _ = fs::remove_file(state_path);
        }
        return Err(err);
    }

    Ok((sequencer_pid, false))
}

fn wait_for_readiness(
    pid: u32,
    timeout_sec: u64,
    log_path: &Path,
    localnet_addr: &str,
) -> DynResult<()> {
    // `timeout_sec` bounds a start that makes no progress, not one that is
    // busy: before it serves RPC, the standalone sequencer re-executes every
    // block it stored (its mocked Bedrock never finalizes a snapshot), so a
    // restart takes longer the older the chain. A growing log is progress.
    let idle_limit = Duration::from_secs(timeout_sec.max(1));
    let started = Instant::now();
    let mut deadline = started + idle_limit;
    let mut log_len = log_len_of(log_path);
    let mut announced = false;

    loop {
        let running = pid_running(pid);
        let ready = running && port_open(localnet_addr);
        if ready {
            return Ok(());
        }

        if !running {
            return Err(LocalnetError::ExitedBeforeReady {
                pid,
                log_tail: read_log_tail(log_path, 60),
            }
            .into());
        }

        let now_len = log_len_of(log_path);
        if now_len != log_len {
            log_len = now_len;
            deadline = Instant::now() + idle_limit;
            if !announced && started.elapsed() >= Duration::from_secs(5) {
                announced = true;
                println!(
                    "sequencer is replaying its chain before serving RPC (this grows with the \
                     chain's age; `logos-scaffold localnet reset` starts a fresh one)…"
                );
            }
        }

        if Instant::now() >= deadline {
            return Err(LocalnetError::StartTimeout {
                timeout_sec,
                pid,
                log_tail: read_log_tail(log_path, 60),
            }
            .into());
        }

        thread::sleep(Duration::from_millis(200));
    }
}

fn log_len_of(log_path: &Path) -> u64 {
    fs::metadata(log_path).map(|m| m.len()).unwrap_or(0)
}

/// Stop the tracked sequencer (if any). Non-printing core shared by the CLI
/// command, the reset flow, and the public API. Informational text lives in
/// `print_stop_outcome`; the `$ kill` echo follows the global echo setting.
fn stop_localnet(state_path: &Path, localnet_port: u16) -> DynResult<LocalnetStopOutcome> {
    let localnet_addr = format!("127.0.0.1:{localnet_port}");
    let report = build_status_report(
        state_path,
        Path::new(".scaffold/logs/sequencer.log"),
        &localnet_addr,
        localnet_port,
    );
    if let Some(pid) = report.tracked_pid {
        let outcome = if report.tracked_running {
            if command_echo_enabled() {
                println!("$ kill {pid} # sequencer");
            }
            let kill_output = Command::new("kill")
                .arg(pid.to_string())
                .output()
                .context("failed to spawn `kill`")?;
            let kill_succeeded = kill_output.status.success();

            // Wait for the process to actually exit, regardless of `kill`'s
            // exit code: TERM may have been delivered even if `kill` returned
            // non-zero (race with reaping). If the process is still alive
            // after the deadline, do not remove the state file — we still
            // legitimately track this pid.
            let pid_timeout = Duration::from_secs(5);
            if !wait_for_pid_exit(pid, pid_timeout) {
                if !kill_succeeded {
                    let stderr = String::from_utf8_lossy(&kill_output.stderr)
                        .trim()
                        .to_string();
                    return Err(LocalnetError::StopKillFailed { pid, stderr }.into());
                }
                return Err(LocalnetError::StopTimeout {
                    pid,
                    timeout_sec: pid_timeout.as_secs(),
                }
                .into());
            }

            // Process exited; wait briefly for the bound socket to be released
            // so an immediate `localnet start` doesn't race the still-bound
            // port. A timeout here is not fatal — the port may be held by a
            // foreign listener that survived our sequencer, and `localnet
            // start` will surface that with a more specific error.
            let _ = wait_for_port_free(&localnet_addr, Duration::from_secs(5));
            LocalnetStopOutcome::Stopped { pid }
        } else {
            LocalnetStopOutcome::ClearedStaleState { pid }
        };

        if state_path.exists() {
            fs::remove_file(state_path)?;
        }
        return Ok(outcome);
    }

    if report.listener_present {
        return Ok(LocalnetStopOutcome::ForeignListener {
            addr: localnet_addr,
            pid: report.listener_pid,
        });
    }

    Ok(LocalnetStopOutcome::NotRunning)
}

fn print_stop_outcome(outcome: &LocalnetStopOutcome, _localnet_addr: &str) {
    match outcome {
        LocalnetStopOutcome::Stopped { .. } => println!("localnet stopped"),
        LocalnetStopOutcome::ClearedStaleState { pid } => {
            println!("sequencer state is stale (pid={pid} not running)");
            println!("localnet stopped");
        }
        LocalnetStopOutcome::ForeignListener { addr, pid } => {
            let pid_text = pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            println!(
                "foreign listener detected on {addr} (pid={pid_text}); not stopping unmanaged process"
            );
        }
        LocalnetStopOutcome::NotRunning => println!("localnet not running"),
    }
}

fn cmd_localnet_status(
    state_path: &Path,
    log_path: &Path,
    as_json: bool,
    localnet_addr: &str,
    localnet_port: u16,
) -> DynResult<()> {
    let report = build_status_report(state_path, log_path, localnet_addr, localnet_port);

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if let Some(pid) = report.tracked_pid {
        println!(
            "tracked sequencer: pid={pid} running={}",
            report.tracked_running
        );
    } else {
        println!("tracked sequencer: not tracked");
    }

    let sequencer_url = format!("http://{localnet_addr}");
    if report.listener_present {
        let pid_text = report
            .listener_pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        println!("listener {sequencer_url}: reachable (pid={pid_text})");
    } else {
        println!("listener {sequencer_url}: not reachable");
    }

    println!("ownership: {}", ownership_label(report.ownership));
    println!("ready: {}", report.ready);
    if !report.remediation.is_empty() {
        println!("next steps:");
        for step in &report.remediation {
            println!("- {step}");
        }
    }

    Ok(())
}

fn ownership_label(ownership: LocalnetOwnership) -> &'static str {
    match ownership {
        LocalnetOwnership::Managed => "managed",
        LocalnetOwnership::Foreign => "foreign",
        LocalnetOwnership::StaleState => "stale_state",
        LocalnetOwnership::ManagedNotReady => "managed_not_ready",
        LocalnetOwnership::Stopped => "stopped",
    }
}

fn cmd_localnet_logs(log_path: &Path, tail: usize, json: bool) -> DynResult<()> {
    let report = build_logs_report(log_path, tail)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if !report.exists {
        println!("log file does not exist yet: {}", log_path.display());
        return Ok(());
    }

    if report.lines.is_empty() {
        println!("log file is empty: {}", log_path.display());
        return Ok(());
    }

    for line in &report.lines {
        println!("{line}");
    }

    Ok(())
}

/// Build the `LocalnetLogsReport` for a sequencer log file. A whitespace-only
/// log reports as existing-but-empty (`lines` empty) so JSON consumers can
/// tell an absent log apart from an empty one without parsing prose.
fn build_logs_report(log_path: &Path, tail: usize) -> DynResult<LocalnetLogsReport> {
    let mut report = LocalnetLogsReport {
        log_path: log_path.display().to_string(),
        exists: false,
        tail,
        lines: Vec::new(),
    };

    // `try_exists()` (not `exists()`): an unreadable log (permission/IO error)
    // must surface as an error, not be reported as a missing log file.
    if !log_path
        .try_exists()
        .with_context(|| format!("checking sequencer log at {}", log_path.display()))?
    {
        return Ok(report);
    }
    report.exists = true;

    let content = fs::read_to_string(log_path)
        .with_context(|| format!("failed to read log file {}", log_path.display()))?;

    // Treat a whitespace-only log as empty. Without this, a log containing
    // only newlines yields `content.lines() == [""]`, so JSON would report a
    // non-empty `lines` array — contradicting the LocalnetLogsReport contract.
    if content.trim().is_empty() {
        return Ok(report);
    }

    let all_lines: Vec<&str> = content.lines().collect();
    let start = all_lines.len().saturating_sub(tail);
    report.lines = all_lines[start..].iter().map(|l| l.to_string()).collect();
    Ok(report)
}

fn build_status_report(
    state_path: &Path,
    log_path: &Path,
    localnet_addr: &str,
    localnet_port: u16,
) -> LocalnetStatusReport {
    let state = read_localnet_state(state_path).unwrap_or_default();
    let tracked_pid = state.sequencer_pid;
    let tracked_running = tracked_pid.map(pid_running).unwrap_or(false);
    let listener_present = port_open(localnet_addr);
    let listener_pid = if listener_present {
        listener_pid(localnet_port)
    } else {
        None
    };

    let ownership = match (tracked_pid, tracked_running, listener_present) {
        (Some(pid), true, true) => match listener_pid {
            Some(listener) if listener == pid => LocalnetOwnership::Managed,
            Some(_) => LocalnetOwnership::Foreign,
            None => LocalnetOwnership::ManagedNotReady,
        },
        (Some(_), true, false) => LocalnetOwnership::ManagedNotReady,
        (Some(_), false, _) => LocalnetOwnership::StaleState,
        (None, _, true) => LocalnetOwnership::Foreign,
        (None, _, false) => LocalnetOwnership::Stopped,
    };

    let ready = tracked_running && listener_present;
    let remediation = match ownership {
        LocalnetOwnership::Managed if ready => vec![],
        LocalnetOwnership::Managed => {
            vec!["Wait a moment and re-run `logos-scaffold localnet status`".to_string()]
        }
        LocalnetOwnership::ManagedNotReady => vec![
            "Run `logos-scaffold localnet logs --tail 200` to inspect startup issues".to_string(),
            "Run `logos-scaffold localnet stop` then `logos-scaffold localnet start`".to_string(),
        ],
        LocalnetOwnership::StaleState => vec![
            "Run `logos-scaffold localnet stop` to clean stale state".to_string(),
            "Run `logos-scaffold localnet start` to restart localnet".to_string(),
        ],
        LocalnetOwnership::Foreign => vec![
            format!("Stop the external listener on {localnet_addr} or choose a clean environment"),
            "Then run `logos-scaffold localnet start`".to_string(),
        ],
        LocalnetOwnership::Stopped => vec!["Run `logos-scaffold localnet start`".to_string()],
    };

    LocalnetStatusReport {
        tracked_pid,
        tracked_running,
        listener_present,
        listener_pid,
        ownership,
        ready,
        log_path: log_path.display().to_string(),
        remediation,
    }
}

fn read_log_tail(log_path: &Path, tail: usize) -> String {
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

// ─── reset ───────────────────────────────────────────────────────────────────

fn cmd_localnet_reset_dry_run(
    project: &Project,
    state_path: &Path,
    log_path: &Path,
    localnet_addr: &str,
    opts: ResetOptions,
    sequencer_bin: &Path,
) -> DynResult<()> {
    let localnet_port = project.config.localnet.port;
    let ResetOptions {
        reset_wallet,
        verify_timeout_sec,
        ..
    } = opts;
    // `sequencer_bin` comes out of the cache-root resolver, which can
    // return either an absolute path (env override, explicit absolute
    // `[repos.lez].path`, or scaffold default cache layer) or a path relative
    // to `project.root` (the portable default for vendored / new projects).
    // State / wallet paths are already joined onto `project.root`. Pass
    // every lez-derived path through `abs` so the dry-run output stays
    // copy-pasteable into a shell regardless of which case applied.
    let abs = |p: &Path| -> PathBuf {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            project.root.join(p)
        }
    };
    let home = sequencer_home(project);
    let sequencer_bin_abs = abs(sequencer_bin);

    println!("dry-run: localnet reset (no changes made)");
    println!(
        "planned: stop sequencer if tracked (state file: {})",
        state_path.display()
    );
    println!(
        "planned: delete sequencer home (config, keys, chain DB) at {} (exists: {})",
        home.display(),
        home.exists()
    );
    println!(
        "planned: forget the programs deployed on it ({})",
        crate::commands::deployments::DEPLOYMENTS_REL
    );
    if reset_wallet {
        let wallet_path = project.root.join(&project.config.wallet_home_dir);
        let wallet_state = wallet_state_path(&project.root);
        println!(
            "planned: delete wallet home at {} (exists: {})",
            wallet_path.display(),
            wallet_path.exists()
        );
        println!(
            "planned: delete wallet state at {} (exists: {})",
            wallet_state.display(),
            wallet_state.exists()
        );
    } else {
        println!("planned: preserve wallet home (pass --reset-wallet to also remove wallet)");
    }
    println!(
        "planned: delete localnet state file {} (exists: {})",
        state_path.display(),
        state_path.exists()
    );
    println!(
        "planned: start sequencer (log: {}), then verify block production (timeout {}s)",
        log_path.display(),
        verify_timeout_sec
    );
    if !sequencer_bin_abs.exists() {
        println!(
            "warning: missing sequencer binary at {}; a real reset would fail before any destructive step",
            sequencer_bin_abs.display()
        );
    } else {
        println!(
            "prerequisite ok: sequencer binary exists at {}",
            sequencer_bin_abs.display()
        );
    }
    let state = read_localnet_state(state_path).unwrap_or_default();
    if let Some(pid) = state.sequencer_pid {
        println!(
            "current tracked sequencer pid: {pid} (running: {})",
            pid_running(pid)
        );
    } else {
        println!("current tracked sequencer pid: none");
    }
    if port_open(localnet_addr) {
        // Foreign-listener case: nothing tracked but the port is held. The
        // real reset stops nothing, then `wait_for_port_free` times out and
        // returns `ResetError::ForeignListener` before any cleanup. Surface
        // that here so the dry-run doesn't silently imply a clean run.
        if state.sequencer_pid.is_none() {
            println!(
                "warning: foreign listener on {localnet_addr} (port {localnet_port}); a real reset would abort with foreign-listener error before any destructive step"
            );
        } else {
            println!("note: listener currently on {localnet_addr} (port {localnet_port})");
        }
    } else {
        println!("note: no listener on {localnet_addr} currently");
    }
    Ok(())
}

/// How `localnet reset` runs. `dry_run` prints the plan and touches nothing;
/// otherwise `yes` must be set, because the reset is destructive.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResetOptions {
    pub(crate) dry_run: bool,
    pub(crate) yes: bool,
    /// Also delete the project wallet (keypairs are unrecoverable).
    pub(crate) reset_wallet: bool,
    /// How long to wait for block production after the restart.
    pub(crate) verify_timeout_sec: u64,
}

pub(crate) fn cmd_localnet_reset(project: &Project, opts: ResetOptions) -> DynResult<()> {
    let ResetOptions {
        dry_run,
        yes,
        reset_wallet,
        verify_timeout_sec,
    } = opts;
    let ctx = localnet_context(project)?;
    let (state_path, log_path, localnet_addr) =
        (&ctx.state_path, &ctx.log_path, &ctx.localnet_addr);
    let localnet_port = ctx.localnet_port;

    let sequencer_bin = ctx.lez.join(SEQUENCER_BIN_REL_PATH);
    if dry_run {
        return cmd_localnet_reset_dry_run(
            project,
            state_path,
            log_path,
            localnet_addr,
            opts,
            &sequencer_bin,
        );
    }

    if !yes {
        let wallet_hint = if reset_wallet {
            " (with --reset-wallet, also deletes wallet keypairs irrecoverably)"
        } else {
            ""
        };
        bail!(
            "localnet reset is destructive: it wipes the sequencer chain DB{wallet_hint}.\n\
             Pass --yes to confirm, or --dry-run to preview the plan first.\n\
             Examples:\n  \
             logos-scaffold localnet reset --dry-run\n  \
             logos-scaffold localnet reset --yes\n  \
             logos-scaffold localnet reset --reset-wallet --yes"
        );
    }

    if !sequencer_bin.exists() {
        return Err(LocalnetError::MissingSequencerBinary {
            path: sequencer_bin.display().to_string(),
        }
        .into());
    }

    println!("stopping sequencer…");
    let stop_outcome = stop_localnet(state_path, localnet_port)?;
    print_stop_outcome(&stop_outcome, localnet_addr);

    // `cmd_localnet_stop` sends SIGTERM without waiting, so the port may still
    // be held by our own sequencer for a short window. Poll briefly for it to
    // free. If it stays open past the deadline, something foreign owns it and
    // we refuse to delete data (restart would fail anyway).
    wait_for_port_free(localnet_addr, Duration::from_secs(5)).map_err(|_| {
        ResetError::ForeignListener {
            addr: localnet_addr.to_string(),
            pid: listener_pid(localnet_port),
        }
    })?;

    reset_cleanup(project, state_path, reset_wallet)?;

    println!("starting sequencer…");
    let (pid, _) = start_localnet(&ctx, 20)?;
    println!("localnet ready (sequencer pid={pid})");

    println!("waiting for block production…");
    verify_block_production(localnet_addr, verify_timeout_sec)
}

/// Deletes on-disk state so the next start begins with a fresh chain.
/// Extracted from `cmd_localnet_reset` so it can be unit-tested without
/// invoking setup or starting a real sequencer.
fn reset_cleanup(project: &Project, state_path: &Path, reset_wallet: bool) -> DynResult<()> {
    remove_dir_if_exists(&sequencer_home(project), "sequencer home")?;
    // The chain is gone, so are the programs deployed on it.
    crate::commands::deployments::clear_deployments(&project.root)?;

    if reset_wallet {
        let wallet_path = project.root.join(&project.config.wallet_home_dir);
        remove_dir_if_exists(&wallet_path, "wallet")?;

        let wallet_state = wallet_state_path(&project.root);
        remove_file_if_exists(&wallet_state, "wallet state")?;
    } else {
        println!("preserving wallet (pass --reset-wallet to delete)");
    }

    remove_file_if_exists(state_path, "localnet state")?;
    Ok(())
}

fn remove_dir_if_exists(path: &Path, label: &str) -> DynResult<()> {
    if path.exists() {
        fs::remove_dir_all(path)
            .with_context(|| format!("failed to delete {label} at {}", path.display()))?;
        println!("deleted {label} at {}", path.display());
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path, label: &str) -> DynResult<()> {
    if path.exists() {
        fs::remove_file(path)
            .with_context(|| format!("failed to delete {label} at {}", path.display()))?;
        println!("deleted {label} at {}", path.display());
    }
    Ok(())
}

/// Poll `localnet_addr` until no listener is accepting, or `timeout` elapses.
fn wait_for_port_free(localnet_addr: &str, timeout: Duration) -> Result<(), ()> {
    let deadline = Instant::now() + timeout;
    loop {
        if !port_open(localnet_addr) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn verify_block_production(localnet_addr: &str, timeout_sec: u64) -> DynResult<()> {
    // `rpc_get_last_block_id` needs a full URL; `localnet_addr` is `host:port`.
    let rpc_url = format!("http://{localnet_addr}");
    let deadline = Instant::now() + Duration::from_secs(timeout_sec.max(1));
    loop {
        if Instant::now() >= deadline {
            return Err(ResetError::BlocksNotProduced { timeout_sec }.into());
        }

        match rpc_get_last_block_id(&rpc_url) {
            Ok(block_height) if block_height > 0 => {
                println!(
                    "localnet reset complete; sequencer producing blocks (block_height={block_height})"
                );
                return Ok(());
            }
            Ok(_) => {
                // block_height == 0 — sequencer is up but no block yet; keep polling
            }
            Err(RpcReachabilityError::Connectivity(_)) => {
                // port may still be coming up; keep polling
            }
            Err(e) => {
                return Err(ResetError::VerificationPollFailed(e.to_string()).into());
            }
        }

        thread::sleep(Duration::from_millis(500));
    }
}

/// Resolve the r0vm binary path from the rzup installation that matches the LEZ risc0 version.
///
/// Reads the risc0-zkvm version from the LEZ Cargo.lock, then looks for an exact-version
/// rzup-managed extension dir: <rzup home>/extensions/v<version>-cargo-risczero-<arch>-<os>/r0vm,
/// where the rzup home is `$RISC0_HOME` when set (as rzup itself resolves it) and `~/.risc0`
/// otherwise.
/// Returns None (without guessing) if the version cannot be determined or the exact path
/// does not exist. The caller should error with a clear diagnostic if None is returned.
pub(crate) fn find_r0vm_path_for_lez(lez: &std::path::Path) -> Option<std::path::PathBuf> {
    expected_r0vm_path_for_lez(lez).filter(|p| p.exists())
}

/// Where rzup would have installed the r0vm that matches the LEZ risc0 version,
/// whether or not it is there. Always absolute, because callers hand it to a
/// child process that runs in a different working directory. `None` when the
/// version or the rzup home cannot be determined.
fn expected_r0vm_path_for_lez(lez: &std::path::Path) -> Option<std::path::PathBuf> {
    // Read risc0-zkvm version from LEZ Cargo.lock
    let lockfile = lez.join("Cargo.lock");
    let lock_content = std::fs::read_to_string(&lockfile).ok()?;
    let risc0_version = parse_risc0_version(&lock_content)?;

    // Determine platform triple (rzup naming convention)
    let arch = if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        "aarch64"
    };
    let os = if cfg!(target_os = "macos") {
        "apple-darwin"
    } else {
        "unknown-linux-gnu"
    };
    let ext_name = format!("v{risc0_version}-cargo-risczero-{arch}-{os}");

    let cwd = std::env::current_dir().ok()?;
    let rzup_home = rzup_home(
        std::env::var_os("RISC0_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        &cwd,
    )?;
    Some(rzup_home.join("extensions").join(&ext_name).join("r0vm"))
}

/// rzup's home directory: `RISC0_HOME` when set and non-empty, else `$HOME/.risc0`.
/// A relative value is resolved against `cwd`, scaffold's own working directory,
/// so the result means the same thing in a child with a different one.
fn rzup_home(
    risc0_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
    cwd: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let dir = match risc0_home.filter(|v| !v.is_empty()) {
        Some(dir) => std::path::PathBuf::from(dir),
        None => std::path::Path::new(home.filter(|v| !v.is_empty())?).join(".risc0"),
    };
    Some(cwd.join(dir))
}

/// Extract risc0-zkvm version from Cargo.lock content.
fn parse_risc0_version(lock_content: &str) -> Option<String> {
    let mut in_risc0_zkvm = false;
    for line in lock_content.lines() {
        let line = line.trim();
        if line == r#"name = "risc0-zkvm""# {
            in_risc0_zkvm = true;
            continue;
        }
        if in_risc0_zkvm {
            if let Some(version) = line
                .strip_prefix("version = \"")
                .and_then(|s| s.strip_suffix('"'))
            {
                return Some(version.to_string());
            }
            if line.starts_with("name =") {
                break;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tempfile::tempdir;

    use std::net::TcpListener;
    use std::time::Duration;

    use super::{
        reset_cleanup, rzup_home, verify_block_production, wait_for_pid_exit, wait_for_port_free,
    };
    use crate::commands::wallet_support::wallet_state_path;
    use crate::error::ResetError;
    use crate::model::{Config, FrameworkConfig, LocalnetConfig, Project, RepoRef, RunConfig};

    fn make_test_project(temp: &tempfile::TempDir) -> (Project, PathBuf) {
        let lez_dir = temp.path().join(".scaffold/cache/repos/lez");
        let wallet_dir = temp.path().join(".scaffold/wallet");
        let state_dir = temp.path().join(".scaffold/state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&lez_dir).unwrap();
        fs::create_dir_all(&wallet_dir).unwrap();

        let config = Config {
            version: "1.0.0".to_string(),
            cache_root: temp.path().join(".scaffold/cache").display().to_string(),
            lez: RepoRef {
                source: String::new(),
                pin: String::new(),
                build: crate::model::RepoBuild::Cargo,
                attr: String::new(),
                attr_platform: std::collections::BTreeMap::new(),
                path: lez_dir.display().to_string(),
            },
            spel: RepoRef::default(),
            basecamp_repo: None,
            lgpm_repo: None,
            wallet_home_dir: ".scaffold/wallet".to_string(),
            framework: FrameworkConfig {
                kind: String::new(),
            },
            build: crate::model::BuildConfig::default(),
            localnet: LocalnetConfig {
                port: 3040,
                risc0_dev_mode: false,
            },
            modules: std::collections::BTreeMap::new(),
            basecamp: None,
            run: RunConfig::default(),
        };

        let project = Project {
            root: temp.path().to_path_buf(),
            config,
        };
        (project, lez_dir)
    }

    #[test]
    fn cleanup_preserves_wallet_by_default() {
        let temp = tempdir().unwrap();
        let (project, _lez) = make_test_project(&temp);

        let wallet_dir = project.root.join(&project.config.wallet_home_dir);
        let marker = wallet_dir.join("keys.json");
        fs::write(&marker, "{}").unwrap();
        let wallet_state = wallet_state_path(&project.root);
        fs::write(&wallet_state, "default_address=Public/demo\n").unwrap();
        let state_path = project.root.join(".scaffold/state/localnet.state");
        fs::write(&state_path, "sequencer_pid=123\n").unwrap();
        let home = super::sequencer_home(&project);
        fs::create_dir_all(home.join("db")).unwrap();

        reset_cleanup(&project, &state_path, false).unwrap();

        assert!(!home.exists(), "the sequencer home should be deleted");
        assert!(!state_path.exists(), "localnet state should be deleted");
        assert!(
            marker.exists(),
            "wallet keypairs must survive default reset"
        );
        assert!(
            wallet_state.exists(),
            "wallet state must survive default reset"
        );
    }

    #[test]
    fn cleanup_deletes_wallet_when_reset_wallet_true() {
        let temp = tempdir().unwrap();
        let (project, _lez) = make_test_project(&temp);

        let wallet_dir = project.root.join(&project.config.wallet_home_dir);
        fs::write(wallet_dir.join("keys.json"), "{}").unwrap();
        let wallet_state = wallet_state_path(&project.root);
        fs::write(&wallet_state, "default_address=Public/demo\n").unwrap();
        let state_path = project.root.join(".scaffold/state/localnet.state");

        reset_cleanup(&project, &state_path, true).unwrap();

        assert!(
            !wallet_dir.exists(),
            "wallet must be deleted with --reset-wallet"
        );
        assert!(
            !wallet_state.exists(),
            "wallet state must be deleted with --reset-wallet"
        );
    }

    #[test]
    fn cleanup_is_idempotent_when_nothing_exists() {
        let temp = tempdir().unwrap();
        let (project, _lez) = make_test_project(&temp);

        let wallet_dir = project.root.join(&project.config.wallet_home_dir);
        fs::remove_dir_all(&wallet_dir).unwrap();
        let state_path = project.root.join(".scaffold/state/localnet.state");

        // No sequencer home, no wallet, no state file — cleanup should succeed silently.
        reset_cleanup(&project, &state_path, true).unwrap();
    }

    #[test]
    fn wait_for_port_free_returns_ok_when_nothing_listening() {
        // Port 1 is privileged and unbound on a user account.
        wait_for_port_free("127.0.0.1:1", Duration::from_millis(200)).unwrap();
    }

    #[test]
    fn wait_for_port_free_times_out_when_listener_stays_open() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let err = wait_for_port_free(&addr, Duration::from_millis(300));
        drop(listener);
        assert!(err.is_err(), "expected timeout while listener was open");
    }

    #[test]
    fn wait_for_pid_exit_returns_true_after_process_dies() {
        // Spawn a long sleep, then SIGKILL it. wait_for_pid_exit must observe
        // the exit within the timeout — this is the success path that
        // `cmd_localnet_stop` relies on before deleting the state file.
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        child.kill().expect("kill sleep");
        let exited = wait_for_pid_exit(pid, Duration::from_secs(2));
        let _ = child.wait();
        assert!(exited, "expected pid {pid} to exit within 2s after SIGKILL");
    }

    #[test]
    fn wait_for_pid_exit_returns_false_when_pid_stays_alive() {
        // While the child is still running, wait_for_pid_exit must time out
        // rather than report success — this is the failure path that
        // `cmd_localnet_stop` relies on to preserve the state file.
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let exited = wait_for_pid_exit(pid, Duration::from_millis(200));
        let _ = child.kill();
        let _ = child.wait();
        assert!(!exited, "expected timeout while pid {pid} was still alive");
    }

    #[test]
    fn verify_block_production_times_out_with_bounded_timeout() {
        // Poll a port nothing is listening on; verification should exit after
        // timeout_sec with BlocksNotProduced rather than hang.
        let err = verify_block_production("127.0.0.1:1", 1).unwrap_err();
        let reset_err = err
            .downcast_ref::<ResetError>()
            .expect("ResetError variant");
        match reset_err {
            ResetError::BlocksNotProduced { timeout_sec } => assert_eq!(*timeout_sec, 1),
            other => panic!("expected BlocksNotProduced, got {other:?}"),
        }
    }

    #[test]
    fn rzup_home_prefers_risc0_home_like_rzup() {
        use std::ffi::OsStr;
        let cwd = PathBuf::from("/work");
        assert_eq!(
            rzup_home(
                Some(OsStr::new("/opt/risc0")),
                Some(OsStr::new("/home/u")),
                &cwd
            ),
            Some(PathBuf::from("/opt/risc0"))
        );
        assert_eq!(
            rzup_home(None, Some(OsStr::new("/home/u")), &cwd),
            Some(PathBuf::from("/home/u/.risc0"))
        );
        assert_eq!(
            rzup_home(Some(OsStr::new("")), Some(OsStr::new("/home/u")), &cwd),
            Some(PathBuf::from("/home/u/.risc0"))
        );
        assert_eq!(rzup_home(None, None, &cwd), None);
    }

    #[test]
    fn rzup_home_resolves_a_relative_risc0_home_against_cwd() {
        // The sequencer runs with `current_dir(lez)`, so a relative path would
        // point it at the wrong place.
        use std::ffi::OsStr;
        let home = rzup_home(
            Some(OsStr::new("rel-risc0")),
            Some(OsStr::new("/home/u")),
            std::path::Path::new("/work"),
        )
        .expect("home");
        assert_eq!(home, PathBuf::from("/work/rel-risc0"));
        assert!(home.is_absolute());
    }
}
