use std::process::Command;

use anyhow::{bail, Context};
use serde_json::json;

use crate::lez::DEV_FUNDER_ACCOUNT_ID;
use crate::process::{render_command, run_forwarded, run_with_stdin, EchoGuard};
use crate::project::load_project;
use crate::DynResult;

use super::wallet_support::{
    default_sequencer_http_url_for_project, ensure_dev_funder_imported, extract_tx_identifier,
    is_confirmation_timeout_failure, load_wallet_runtime, read_default_wallet_address,
    resolve_wallet_address, sequencer_connectivity_failure, sequencer_unreachable_hint,
    set_wallet_home_env, summarize_command_failure, wallet_state_path,
    write_default_wallet_address,
};

/// Result of a wallet topup attempt. `cmd_run` distinguishes the
/// confirmation-timeout case so the pipeline can bail before deploy
/// rather than continue with uncertain funding. Standalone `wallet topup`
/// treats both as success (matching prior behavior).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopupOutcome {
    Success,
    /// The topup was submitted but confirmation timed out — funding is
    /// uncertain. `message` carries the full diagnostic (address, network,
    /// tx identifier when known).
    ConfirmationTimeout {
        message: String,
    },
}

/// Captured output of `wallet account list`, shared by `--json` mode and the
/// public API.
#[derive(Debug, Clone, serde::Serialize)]
pub struct WalletListReport {
    /// Rendered wallet command that produced this output.
    pub command: String,
    /// Exit code (`128 + signal` when killed by a signal, `-1` if unknown).
    pub exit_code: i32,
    /// The account lines of stdout (trimmed), such as `/ Public/<id>` or
    /// `/0 Public/<id>`. Other output (`--long` detail lines, `Stored statistics at …`) is
    /// left out; `stdout` has it all.
    pub accounts: Vec<String>,
    /// Raw stdout from the wallet binary.
    pub stdout: String,
    /// Raw stderr from the wallet binary.
    pub stderr: String,
}

/// Run `wallet account list` for `project` and capture the output. Used by
/// `wallet list --json` and the public API.
pub(crate) fn wallet_list_for_project(
    project: &crate::model::Project,
    long: bool,
) -> DynResult<WalletListReport> {
    let wallet = load_wallet_runtime(project)?;

    let mut command = Command::new(&wallet.wallet_binary);
    set_wallet_home_env(&mut command, &wallet.wallet_home);
    command.arg("account").arg("list");
    if long {
        command.arg("--long");
    }

    let rendered_command = render_command(&command);
    let output = command
        .output()
        .context("failed to execute wallet list command")?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    // Always emit a number: a wallet killed by a signal has no exit code,
    // so map that to the shell convention `128 + signal` (else -1) rather
    // than letting `exit_code` serialize as `null`.
    let exit_code = output.status.code().unwrap_or_else(|| {
        use std::os::unix::process::ExitStatusExt;
        output.status.signal().map(|s| 128 + s).unwrap_or(-1)
    });
    let accounts = account_lines(&stdout);

    Ok(WalletListReport {
        command: rendered_command,
        exit_code,
        accounts,
        stdout,
        stderr,
    })
}

/// The lines of `wallet account list` output that name an account (`Public/<id>` or
/// `Private/<id>`), trimmed. The wallet also prints bookkeeping such as `Stored statistics at
/// <path>`, which is not an account and must not reach `WalletListReport::accounts`.
fn account_lines(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("Public/") || line.contains("Private/"))
        .map(ToString::to_string)
        .collect()
}

/// Set the project default wallet address; returns the normalized form.
pub(crate) fn wallet_default_set_for_project(
    project: &crate::model::Project,
    address: &str,
) -> DynResult<String> {
    write_default_wallet_address(&project.root, address)
}

#[derive(Debug, Clone)]
pub(crate) enum WalletAction {
    List {
        long: bool,
        json: bool,
    },
    Proxy {
        args: Vec<String>,
    },
    Topup {
        address: Option<String>,
        dry_run: bool,
        json: bool,
    },
    DefaultSet {
        address: String,
    },
}

pub(crate) fn cmd_wallet(action: WalletAction) -> DynResult<()> {
    let project = load_project()?;

    match action {
        WalletAction::List { long, json } => cmd_wallet_list(&project, long, json),
        WalletAction::Proxy { args } => cmd_wallet_proxy(&project, &args),
        WalletAction::Topup {
            address,
            dry_run,
            json,
        } => cmd_wallet_topup(&project, address, dry_run, json),
        WalletAction::DefaultSet { address } => cmd_wallet_default_set(&project, &address),
    }
}

fn cmd_wallet_list(project: &crate::model::Project, long: bool, json: bool) -> DynResult<()> {
    if json {
        // Capture the inner wallet output and re-emit a structured envelope so
        // consumers can read `exit_code` instead of guessing success from text.
        // `accounts` is the best-effort line split; `stdout`/`stderr` keep the
        // raw output for callers that need the wallet's own formatting.
        // `command` is the actual rendered invocation (binary + args, so it
        // reflects `--long`) rather than a hard-coded label.
        let report = wallet_list_for_project(project, long)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        if report.exit_code != 0 {
            bail!("wallet account list failed");
        }
        return Ok(());
    }

    // Capture, then print from here: a reader that hangs up (`| head`) then
    // ends scaffold by SIGPIPE like any Unix tool, instead of making the
    // wallet panic on a broken stdout (and scaffold report that as a failure).
    let report = wallet_list_for_project(project, long)?;
    if crate::process::command_echo_enabled() {
        println!("$ {}", report.command);
    }
    {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        out.write_all(report.stdout.as_bytes())?;
        out.flush()?;
    }
    eprint!("{}", report.stderr);
    if report.exit_code != 0 {
        bail!(
            "failed to execute wallet list command: wallet account list failed with exit status: {}",
            report.exit_code
        );
    }
    Ok(())
}

pub(crate) fn cmd_wallet_proxy(project: &crate::model::Project, args: &[String]) -> DynResult<()> {
    if args.is_empty() {
        bail!("wallet passthrough requires at least one argument after `--`. Example: `logos-scaffold wallet -- account list`");
    }

    let wallet = load_wallet_runtime(project)?;

    let mut command = Command::new(&wallet.wallet_binary);
    set_wallet_home_env(&mut command, &wallet.wallet_home);
    for arg in args {
        command.arg(arg);
    }

    run_forwarded(&mut command, "wallet passthrough command")
        .context("wallet passthrough command failed")?;

    Ok(())
}

fn cmd_wallet_topup(
    project: &crate::model::Project,
    address: Option<String>,
    dry_run: bool,
    json: bool,
) -> DynResult<()> {
    match cmd_wallet_topup_inner(project, address, dry_run, json)? {
        TopupOutcome::Success => Ok(()),
        TopupOutcome::ConfirmationTimeout { message } => bail!("{message}"),
    }
}

/// Print the structured error object to stdout. Used in `--json` mode right
/// before a `bail!` so machine consumers get a categorized `reason` instead of
/// substring-matching the wallet's stderr — and the same `address` / `method`
/// / `network` context the success / dry_run / pending objects carry, so error
/// handling isn't missing what was attempted.
fn emit_topup_error_json(reason: &str, message: &str, address: &str, network: &str) {
    let report = json!({
        "status": "error",
        "reason": reason,
        "address": address,
        "method": TOPUP_METHOD,
        "network": network,
        // Always present (null here) so the object shape is stable across
        // every `status` and consumers don't need per-status conditional keys.
        "tx": serde_json::Value::Null,
        "message": message,
    });
    if let Ok(text) = serde_json::to_string_pretty(&report) {
        println!("{text}");
    }
}

/// How `wallet topup` funds an account, as reported in its output.
const TOPUP_METHOD: &str = "dev funder transfer";
/// Native tokens one `wallet topup` moves. The localnet genesis gives the
/// dev funder 10^13, so this covers a thousand top-ups.
pub(crate) const TOPUP_AMOUNT: u128 = 10_000_000_000;

pub(crate) fn cmd_wallet_topup_inner(
    project: &crate::model::Project,
    address: Option<String>,
    dry_run: bool,
    json: bool,
) -> DynResult<TopupOutcome> {
    // In JSON mode, keep stdout clean: suppress the `$ <cmd>` echoes so the
    // only thing on stdout is the structured object we emit at the end.
    let _echo_guard = json.then(EchoGuard::suppress);
    let wallet = load_wallet_runtime(project)?;
    let default_address = read_default_wallet_address(&project.root)?;
    let resolved_to = resolve_wallet_address(address.as_deref(), default_address.as_deref())?;
    let sequencer_addr = wallet
        .sequencer_addr
        .clone()
        .unwrap_or_else(|| default_sequencer_http_url_for_project(project));
    let wallet_home = wallet.wallet_home.as_os_str().to_string_lossy().to_string();
    let funder = format!("Public/{DEV_FUNDER_ACCOUNT_ID}");
    if resolved_to == funder {
        bail!(
            "wallet topup destination {resolved_to} is the dev funder itself; pick another \
             account (`logos-scaffold wallet list`) or set one with \
             `logos-scaffold wallet default set <address>`."
        );
    }

    let mut send_command = Command::new(&wallet.wallet_binary);
    set_wallet_home_env(&mut send_command, &wallet.wallet_home);
    send_command
        .arg("auth-transfer")
        .arg("send")
        .arg("--from")
        .arg(&funder)
        .arg("--to")
        .arg(&resolved_to)
        .arg("--amount")
        .arg(TOPUP_AMOUNT.to_string());
    // A transfer to a private account is a privacy-preserving transaction,
    // which the wallet proves. Prove the way the localnet verifies
    // (`[localnet].risc0_dev_mode`): a dev-mode chain accepts dev-mode
    // receipts, and a real proof needs far more time and memory.
    if project.config.localnet.risc0_dev_mode && std::env::var_os("RISC0_DEV_MODE").is_none() {
        send_command.env("RISC0_DEV_MODE", "1");
    }

    if dry_run {
        if json {
            let report = json!({
                "status": "dry_run",
                "address": resolved_to,
                "method": TOPUP_METHOD,
                "amount": TOPUP_AMOUNT.to_string(),
                "network": sequencer_addr,
                // Stable shape: no tx exists for a dry run, but keep the key.
                "tx": serde_json::Value::Null,
                "wallet_home": wallet_home,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(TopupOutcome::Success);
        }
        println!("dry-run: wallet topup command will not be executed");
        println!("{}={wallet_home}", crate::constants::WALLET_HOME_ENV);
        println!("planned preflight: import the dev funder key into the wallet if it is missing");
        println!("$ {}", render_command(&send_command));
        println!("planned wallet: {resolved_to}");
        println!("planned method: {TOPUP_METHOD} ({TOPUP_AMOUNT} from {funder})");
        println!("planned network: local sequencer ({sequencer_addr})");
        return Ok(TopupOutcome::Success);
    }

    // A wallet home recreated by hand (or by `--reset-wallet`) self-heals
    // here instead of failing the transfer.
    if let Err(err) = ensure_dev_funder_imported(&wallet.wallet_binary, &wallet.wallet_home) {
        let summary = format!("{err:#}");
        if json {
            emit_topup_error_json("funder", &summary, &resolved_to, &sequencer_addr);
        }
        bail!("wallet topup could not prepare the dev funder: {summary}");
    }

    let output = run_with_stdin(send_command, String::new())
        .context("failed to execute wallet topup command")?;

    if !output.status.success() {
        let summary = summarize_command_failure(&output.stdout, &output.stderr);
        let combined = format!("{}\n{}", output.stdout, output.stderr);
        // Confirmation timeout is checked BEFORE connectivity: once `combined`
        // is stdout+stderr, a sequencer dying mid-transfer can carry both the
        // "transaction not found in preconfigured amount of blocks" line and a
        // transport token. This tx reached the sequencer but did not settle, so
        // it must be reported as pending (with its tx id) rather than as an
        // unreachable sequencer. `sequencer_connectivity_failure` no longer
        // excludes the confirmation phrase itself, so this ordering is what owns
        // the hand-off.
        if is_confirmation_timeout_failure(&combined) {
            let message = confirmation_timeout_message(
                &resolved_to,
                &sequencer_addr,
                &output.stdout,
                &output.stderr,
            );
            if json {
                let report = json!({
                    "status": "pending",
                    "address": resolved_to,
                    "method": TOPUP_METHOD,
                    "network": sequencer_addr,
                    "tx": extract_tx_identifier(&output.stdout, &output.stderr),
                    "message": message,
                });
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            return Ok(TopupOutcome::ConfirmationTimeout { message });
        }
        if sequencer_connectivity_failure(&combined, &sequencer_addr) {
            if json {
                emit_topup_error_json(
                    "connectivity",
                    &format!("wallet topup failed: {summary}"),
                    &resolved_to,
                    &sequencer_addr,
                );
            }
            bail!(
                "wallet topup failed: {summary}\n{}",
                sequencer_unreachable_hint(&sequencer_addr)
            );
        }
        if json {
            emit_topup_error_json(
                "failed",
                &format!("wallet topup failed: {summary}"),
                &resolved_to,
                &sequencer_addr,
            );
        }
        bail!(
            "wallet topup failed: {summary}\nHint: run `logos-scaffold wallet list` to inspect addresses, then retry with `--address` or set a default wallet."
        );
    }

    let tx = extract_tx_identifier(&output.stdout, &output.stderr);
    if json {
        let report = json!({
            "status": "success",
            "address": resolved_to,
            "method": TOPUP_METHOD,
            "network": sequencer_addr,
            "tx": tx,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(TopupOutcome::Success);
    }

    println!("wallet topup complete");
    println!("  Address: {resolved_to}");
    println!("  Method: {TOPUP_METHOD} ({TOPUP_AMOUNT})");
    println!("  Network: local sequencer ({sequencer_addr})");
    if let Some(tx) = tx {
        println!("  Tx: {tx}");
    }

    Ok(TopupOutcome::Success)
}

fn confirmation_timeout_message(
    resolved_to: &str,
    sequencer_addr: &str,
    stdout: &str,
    stderr: &str,
) -> String {
    // Submission reached the sequencer but confirmation didn't arrive before
    // the wallet binary's timeout. We genuinely don't know whether the topup
    // landed, so callers must treat this as uncertain funding.
    let tx_line = match extract_tx_identifier(stdout, stderr) {
        Some(tx) => format!("\n  Tx: {tx}"),
        None => String::new(),
    };
    format!(
        "wallet topup submitted, but confirmation timed out (status: pending — topup may still land)\n  \
         Address: {resolved_to}\n  \
         Method: dev funder transfer\n  \
         Network: local sequencer ({sequencer_addr}){tx_line}\n  \
         Hint: verify balance with `logos-scaffold wallet -- account list`, or retry with `logos-scaffold wallet topup`."
    )
}

fn cmd_wallet_default_set(project: &crate::model::Project, address: &str) -> DynResult<()> {
    let normalized_address = wallet_default_set_for_project(project, address)?;
    let state_path = wallet_state_path(&project.root);

    println!("default wallet updated");
    println!("  Address: {normalized_address}");
    println!("  State file: {}", state_path.display());

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::account_lines;

    #[test]
    fn account_lines_keep_accounts_and_drop_wallet_bookkeeping() {
        let out = "/ Public/8FaqUzcLd7ju78qjHV1K8qgjJtVrESzZobs3pK6uEebk\n\
                   /0 Public/9owMQcay9MtU4HNhiyZ9TVeiGvhArVUKVHBNsPmDUELH\n\
                   Preconfigured Private/9r4ecVLRxUPjADxZ3yubtDa4yy9MrpK7EtQUVHp4dUKQ\n\
                   \n\
                   Stored statistics at /tmp/p/.scaffold/wallet/statistics.json\n";
        assert_eq!(
            account_lines(out),
            vec![
                "/ Public/8FaqUzcLd7ju78qjHV1K8qgjJtVrESzZobs3pK6uEebk",
                "/0 Public/9owMQcay9MtU4HNhiyZ9TVeiGvhArVUKVHBNsPmDUELH",
                "Preconfigured Private/9r4ecVLRxUPjADxZ3yubtDa4yy9MrpK7EtQUVHp4dUKQ",
            ]
        );
    }

    #[test]
    fn account_lines_of_an_empty_listing_is_empty() {
        assert!(account_lines("Stored statistics at /x\n").is_empty());
    }
}
