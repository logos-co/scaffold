use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context};
use walkdir::WalkDir;

use crate::constants::{FRAMEWORK_KIND_SPEL, SPEL_BIN_REL_PATH};
use crate::model::Project;
use crate::process::{run_with_stdin, EchoGuard};
use crate::project::{load_project, resolve_repo_path};
use crate::DynResult;

use super::deployments::record_deployment;
use super::wallet_support::{
    default_sequencer_http_url_for_project, load_wallet_runtime, probe_sequencer_reachable,
    read_default_wallet_address, rpc_get_last_block_id, sequencer_connectivity_failure_with_probe,
    sequencer_unreachable_hint, set_wallet_home_env, summarize_command_failure,
    RpcReachabilityError,
};

/// Roots searched for guest `.bin` artefacts. Four layouts exist: risc0's
/// default workspace layout emits to `target/riscv-guest/...` (what
/// `embed_methods()` produces for the default template), sub-crate builds can
/// land in `methods/target/...`, the deterministic Docker build
/// (`[build].guest = "docker"`) emits to
/// `target/riscv-guest-docker/riscv32im-risc0-zkvm-elf/docker/`, and
/// `cargo risczero build` (`make build` in spel projects) writes to
/// `guest/target/riscv32im-risc0-zkvm-elf/docker/`. Discovery walks all four
/// so renamed projects work regardless of which layout cargo/risc0 chose.
const GUEST_BIN_SEARCH_ROOTS: &[&str] = &[
    crate::constants::GUEST_DOCKER_TARGET_DIR,
    "target/riscv-guest",
    "methods/target",
    SPEL_GUEST_TARGET_DIR,
];

/// Where `cargo risczero build` (`make build` in spel projects) writes guests.
const SPEL_GUEST_TARGET_DIR: &str = "guest/target";

/// Where a project keeps its guest program sources, one `<name>.rs` per
/// program: `methods/guest/src/bin` for the default template, `guest/src/bin`
/// for a spel project (spel 0.8's layout).
pub(crate) fn program_sources_dir(project: &Project) -> PathBuf {
    if project.config.framework.kind == FRAMEWORK_KIND_SPEL {
        project.root.join("guest/src/bin")
    } else {
        project.root.join("methods/guest/src/bin")
    }
}

pub(crate) fn cmd_deploy(
    program_name: Option<String>,
    program_path: Option<PathBuf>,
    json: bool,
) -> DynResult<()> {
    let project = load_project()?;
    let results = deploy_for_project(&project, program_name, program_path, json)?;

    let failed_count = results
        .iter()
        .filter(|result| matches!(result.status, DeployStatus::Failed))
        .count();
    if failed_count > 0 {
        if results.len() == 1 {
            bail!("deploy failed: {}", results[0].detail);
        }
        bail!("deploy completed with {failed_count} failed program(s)");
    }

    Ok(())
}

/// Deploy guest programs for `project`. Returns one `DeployResult` per
/// attempted program; the caller decides whether failures are fatal. With
/// `json = true` the CLI JSON object is printed and `$ <cmd>` echoes are
/// suppressed; with `json = false` per-program progress lines stream to
/// stdout (API callers should read the returned results, not the output).
pub(crate) fn deploy_for_project(
    project: &crate::model::Project,
    program_name: Option<String>,
    program_path: Option<PathBuf>,
    json: bool,
) -> DynResult<Vec<DeployResult>> {
    let wallet = load_wallet_runtime(project)?;
    let spel_bin =
        resolve_repo_path(project, &project.config.spel, "spel")?.join(SPEL_BIN_REL_PATH);
    if !spel_bin.is_file() {
        bail!(
            "vendored spel binary not found at {}; deploys go through `spel deploy`. Run \
             `logos-scaffold setup` first.",
            spel_bin.display()
        );
    }
    let Some(payer) = read_default_wallet_address(&project.root)? else {
        bail!(
            "deploy needs a funded fee payer, and no default wallet is set. Run \
             `logos-scaffold setup` (it creates one) and `logos-scaffold wallet topup`."
        );
    };
    let sequencer_addr = wallet
        .sequencer_addr
        .clone()
        .unwrap_or_else(|| default_sequencer_http_url_for_project(project));

    // (program, binary) pairs to deploy, or a recorded failure for a program
    // whose binary is missing.
    let mut targets: Vec<(String, Option<PathBuf>)> = Vec::new();
    if let Some(custom_path) = program_path {
        if !custom_path.exists() {
            bail!("program binary not found at `{}`", custom_path.display());
        }
        let name = custom_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();
        targets.push((name, Some(custom_path)));
    } else {
        let available_programs = discover_deployable_programs(project)?;
        if available_programs.is_empty() {
            bail!(
                "no deployable programs found in `{}`",
                program_sources_dir(project).display()
            );
        }
        let selected_programs = resolve_selected_programs(program_name, &available_programs)?;
        let discovered = discover_project_binaries(project, &selected_programs);
        // stderr, so `--json` stdout stays a single object.
        for (_, ignored) in ignored_docker_artifacts(project, &selected_programs) {
            eprintln!(
                "note: ignoring {} — docker output outside {} is not from `lgs build`, \
                 which decides what deploy ships",
                ignored.display(),
                owned_docker_root(project)
            );
        }
        for program in selected_programs {
            let binary = discovered.get(&program).cloned();
            targets.push((program, binary));
        }
    }

    preflight_sequencer_reachability(&sequencer_addr)?;

    // Suppress the per-subprocess `$ <cmd>` echoes while `--json` is in
    // effect so stdout stays a single JSON object.
    let _echo_guard = json.then(EchoGuard::suppress);

    // The reachability probe's answer is the same for every program in this
    // run, so cache it: a sequencer dying mid-deploy costs one probe.
    let cached_reachable: std::cell::Cell<Option<bool>> = std::cell::Cell::new(None);
    let probe_once = |addr: &str| match cached_reachable.get() {
        Some(reachable) => reachable,
        None => {
            let reachable = probe_sequencer_reachable(addr);
            cached_reachable.set(Some(reachable));
            reachable
        }
    };

    let is_spel = project.config.framework.kind == FRAMEWORK_KIND_SPEL;
    let mut results = Vec::new();
    for (program, binary_path) in targets {
        let Some(binary_path) = binary_path else {
            if !json {
                let searched = GUEST_BIN_SEARCH_ROOTS
                    .iter()
                    .map(|r| project.root.join(r).display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("FAIL {program} deployment failed");
                println!("  Error: missing binary `{program}.bin` (searched: {searched})");
                println!("  Hint: run `logos-scaffold build` first.");
            }
            results.push(DeployResult::failed(
                program,
                "missing program binary".to_string(),
            ));
            continue;
        };

        // `spel deploy` creates the header and segment accounts, uploads the
        // program through `program_loader`, checks the header landed, and
        // prints its address alone on stdout. In a spel project it also
        // records the address in spel.toml (what `lgs spel -- send` reads);
        // elsewhere `--no-save` keeps it out of any spel.toml.
        let mut command = Command::new(&spel_bin);
        set_wallet_home_env(&mut command, &wallet.wallet_home);
        command
            .current_dir(&project.root)
            .arg("deploy")
            .arg(&binary_path)
            .arg("--fee-payer")
            .arg(&payer);
        if !is_spel {
            command.arg("--no-save");
        }
        let output = match run_with_stdin(command, String::new()) {
            Ok(output) => output,
            Err(err) => {
                if !json {
                    println!("FAIL {program} deployment failed");
                    println!("  Error: failed to execute spel deploy: {err}");
                }
                results.push(DeployResult::failed(
                    program,
                    format!("spel deploy invocation failed: {err}"),
                ));
                continue;
            }
        };

        let address = output
            .stdout
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| is_base58_account_id(line))
            .map(str::to_string);
        let Some(address) = address.filter(|_| output.status.success()) else {
            let summary = summarize_command_failure(&output.stdout, &output.stderr);
            let combined = format!("{}\n{}", output.stdout, output.stderr);
            let connectivity_failure =
                sequencer_connectivity_failure_with_probe(&combined, &sequencer_addr, probe_once);
            if !json {
                println!("FAIL {program} deployment failed");
                println!("  Error: {summary}");
                if connectivity_failure {
                    println!("  Hint: {}", sequencer_unreachable_hint(&sequencer_addr));
                } else if combined.contains("nsufficient") || combined.contains("balance") {
                    println!(
                        "  Hint: the fee payer {payer} may be out of funds; run \
                         `logos-scaffold wallet topup`."
                    );
                } else {
                    println!("  Hint: inspect `logos-scaffold localnet logs` and retry.");
                }
            }
            let detail = if connectivity_failure {
                format!("{summary}; sequencer connectivity failure")
            } else {
                summary
            };
            results.push(DeployResult::failed(program, detail));
            continue;
        };

        record_deployment(&project.root, &program, &address)?;
        if !json {
            println!("OK  {program} deployed");
            println!("  Binary: {}", binary_path.display());
            println!("  program_id: {address}");
        }
        results.push(DeployResult {
            program,
            status: DeployStatus::Deployed,
            detail: "deployed through program_loader; the header account is the program id"
                .to_string(),
            tx: None,
            program_id: Some(address),
        });
    }

    let success_count = results
        .iter()
        .filter(|result| matches!(result.status, DeployStatus::Deployed))
        .count();
    let failed_count = results.len() - success_count;

    if json {
        let entries: Vec<serde_json::Value> =
            results.iter().map(render_deploy_result_json).collect();
        let value = serde_json::json!({ "deploys": entries });
        println!("{}", serde_json::to_string(&value)?);
    } else {
        println!("Summary:");
        println!("  Succeeded: {success_count}");
        println!("  Failed: {failed_count}");
        println!("  Results:");
        for result in &results {
            println!("    {}: {}", result.program, result.status.label());
            // A deploy's address is printed above; only a failure needs its why.
            if matches!(result.status, DeployStatus::Failed) {
                println!("      {}", result.detail);
            }
        }
    }

    Ok(results)
}

/// A 32-byte base58 account id (what `spel deploy` prints on success).
fn is_base58_account_id(text: &str) -> bool {
    !text.is_empty()
        && bs58::decode(text)
            .into_vec()
            .is_ok_and(|bytes| bytes.len() == 32)
}

pub(crate) fn render_deploy_result_json(result: &DeployResult) -> serde_json::Value {
    // serde_json handles every escape RFC 8259 mandates (control chars, \u
    // sequences, embedded quotes, ANSI escapes). Hand-rolling the JSON here
    // would re-introduce the `summarize_command_failure`-passes-tabs-through
    // bug class.
    let mut obj = serde_json::Map::new();
    obj.insert(
        "status".to_string(),
        serde_json::Value::String(result.status.label().to_string()),
    );
    obj.insert(
        "program".to_string(),
        serde_json::Value::String(result.program.clone()),
    );
    if let Some(tx) = &result.tx {
        obj.insert("tx".to_string(), serde_json::Value::String(tx.clone()));
    }
    match result.status {
        DeployStatus::Deployed => {
            if let Some(id) = &result.program_id {
                obj.insert(
                    "program_id".to_string(),
                    serde_json::Value::String(id.clone()),
                );
            }
        }
        DeployStatus::Failed => {
            obj.insert(
                "error".to_string(),
                serde_json::Value::String(result.detail.clone()),
            );
        }
    }
    serde_json::Value::Object(obj)
}

fn preflight_sequencer_reachability(sequencer_addr: &str) -> DynResult<()> {
    match rpc_get_last_block_id(sequencer_addr) {
        Ok(_) => Ok(()),
        Err(RpcReachabilityError::Connectivity(err)) => {
            bail!(
                "cannot deploy programs: {err}\n{}",
                sequencer_unreachable_hint(sequencer_addr)
            )
        }
        Err(err) => {
            // stderr, not stdout: this runs before the `--json` echo guard is
            // installed at both call sites, so a `println!` here interleaves a
            // non-JSON warning into a `--json` stdout stream and breaks `jq`.
            // The warning is diagnostic, so stderr is the right sink regardless
            // of `--json`.
            eprintln!(
                "warning: sequencer reachability probe failed ({err}); continuing with wallet submission mode"
            );
            Ok(())
        }
    }
}

pub(crate) fn discover_deployable_programs(project: &Project) -> DynResult<Vec<String>> {
    let programs_dir = program_sources_dir(project);
    if !programs_dir.exists() {
        bail!(
            "missing deployable program directory at {}",
            programs_dir.display()
        );
    }

    let mut programs = Vec::new();
    for entry in fs::read_dir(&programs_dir)
        .with_context(|| format!("failed to read {}", programs_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        programs.push(stem.to_string());
    }

    programs.sort();
    Ok(programs)
}

fn resolve_selected_programs(
    requested_program: Option<String>,
    available_programs: &[String],
) -> DynResult<Vec<String>> {
    if requested_program.is_none() {
        return Ok(available_programs.to_vec());
    }

    let raw = requested_program.unwrap_or_default();
    let candidate = raw.trim().trim_end_matches(".bin").to_string();
    if candidate.is_empty() {
        bail!("program name cannot be empty");
    }

    if available_programs
        .iter()
        .any(|program| program == &candidate)
    {
        return Ok(vec![candidate]);
    }

    bail!(
        "unknown program `{candidate}`. Available programs: {}",
        available_programs.join(", ")
    )
}

/// Outcome of one program deployment attempt.
#[derive(Clone, Debug, serde::Serialize)]
pub struct DeployResult {
    pub program: String,
    pub status: DeployStatus,
    pub detail: String,
    /// Transaction identifier, when one is reported. `spel deploy` sends
    /// several transactions per program, so today this is always `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx: Option<String>,
    /// The program's on-chain address (its `program_loader` header account,
    /// base58) — what calls address it by.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program_id: Option<String>,
}

impl DeployResult {
    fn failed(program: String, detail: String) -> Self {
        Self {
            program,
            status: DeployStatus::Failed,
            detail,
            tx: None,
            program_id: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeployStatus {
    Deployed,
    Failed,
}

impl DeployStatus {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            DeployStatus::Deployed => "deployed",
            DeployStatus::Failed => "failed",
        }
    }
}

fn is_valid_program_name(program: &str) -> bool {
    !program.is_empty()
        && program.len() <= 128
        && !program.contains('/')
        && !program.contains('\\')
        && !program.contains("..")
}

/// The search root whose `<triple>/docker/` output is scaffold's own build
/// artefact for this project, and so earns the top discovery rank.
///
/// For spel projects that is `guest/target`, where `make build`
/// (`cargo risczero build`) writes. For everything else it is
/// [`GUEST_DOCKER_TARGET_DIR`](crate::constants::GUEST_DOCKER_TARGET_DIR),
/// which `lgs build` populates in `docker` mode and deletes in `local` mode.
pub(crate) fn owned_docker_root(project: &Project) -> &'static str {
    if project.config.framework.kind == FRAMEWORK_KIND_SPEL {
        SPEL_GUEST_TARGET_DIR
    } else {
        crate::constants::GUEST_DOCKER_TARGET_DIR
    }
}

/// `docker/` artefacts (a `docker` directory directly under a `riscv32im*`
/// one, in any search root and at any depth) that discovery demoted because
/// they sit outside the root the project owns, and that `deploy` does not
/// ship. Discovery demotes them on purpose; `deploy` names them so a
/// deliberately hand-built reproducible ELF is not passed over without a
/// word. Taken from the same walk as [`discover_project_binaries`], so the
/// note and the ranking cannot disagree about which paths count.
pub(crate) fn ignored_docker_artifacts(
    project: &Project,
    programs: &[String],
) -> Vec<(String, PathBuf)> {
    let discovery = walk_program_binaries(&project.root, programs, owned_docker_root(project));
    discovery
        .demoted_docker
        .into_iter()
        .filter(|(program, path)| discovery.chosen.get(program) != Some(path))
        .collect()
}

/// [`discover_program_binaries`] for a loaded project, with the docker rank
/// scoped to the root that project kind owns.
pub(crate) fn discover_project_binaries(
    project: &Project,
    programs: &[String],
) -> HashMap<String, PathBuf> {
    discover_program_binaries(&project.root, programs, owned_docker_root(project))
}

/// Walk every `GUEST_BIN_SEARCH_ROOTS` once and return a `program -> binary_path`
/// map. Only paths whose components include a `riscv32im*` target triple match.
///
/// Ranking, highest first:
///
/// 1. a `docker` component *directly under* the `riscv32im*` one — the
///    deterministic `cargo risczero build` output, whose layout is always
///    `<target-dir>/riscv32im-risc0-zkvm-elf/docker/`;
/// 2. a `release` component — the host-toolchain `embed_methods()` output;
/// 3. anything else (a `debug` build) as a last-resort fallback.
///
/// Docker outranks release because a `docker/` artefact only exists when a
/// deterministic build produced it, and `lgs build` deletes that tree whenever
/// it runs in `local` mode — so if both are present, docker is the one the
/// last build meant (scaffold#259). The adjacency requirement keeps a guest
/// crate (or any other directory) that happens to be named `docker` from
/// being promoted: `embed_methods()` puts package names *above* the target
/// triple, never below it. Within a rank the shallowest path wins, preferring
/// the canonical risc0 layout over nested workspace duplicates.
///
/// The docker rank is further confined to `docker_root`, the one search root
/// whose `docker/` tree scaffold itself writes and clears (see
/// [`owned_docker_root`]). A `docker/`-shaped leftover anywhere else — a
/// hand-run `cargo risczero build` in a default project, say — is never
/// cleared by `lgs build`, so letting it outrank a fresh `release/` build
/// would make every later deploy ship stale bytes. Such paths fall through to
/// the debug fallback instead.
pub(crate) fn discover_program_binaries(
    project_root: &Path,
    programs: &[String],
    docker_root: &str,
) -> HashMap<String, PathBuf> {
    walk_program_binaries(project_root, programs, docker_root).chosen
}

/// What one walk of the search roots found.
struct Discovery {
    /// `program -> binary` by the ranking on [`discover_program_binaries`].
    chosen: HashMap<String, PathBuf>,
    /// Every `docker/` artefact denied the docker rank because it is outside
    /// `docker_root`, in walk order.
    demoted_docker: Vec<(String, PathBuf)>,
}

fn walk_program_binaries(project_root: &Path, programs: &[String], docker_root: &str) -> Discovery {
    let mut demoted_docker = Vec::new();
    let wanted: HashMap<String, &str> = programs
        .iter()
        .filter(|p| is_valid_program_name(p))
        .map(|p| (format!("{p}.bin"), p.as_str()))
        .collect();
    if wanted.is_empty() {
        return Discovery {
            chosen: HashMap::new(),
            demoted_docker,
        };
    }

    let mut docker: HashMap<String, (usize, PathBuf)> = HashMap::new();
    let mut release: HashMap<String, (usize, PathBuf)> = HashMap::new();
    let mut debug_fallback: HashMap<String, (usize, PathBuf)> = HashMap::new();

    for root in GUEST_BIN_SEARCH_ROOTS {
        let search_dir = project_root.join(root);
        if !search_dir.exists() {
            continue;
        }
        for entry in WalkDir::new(&search_dir)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let path = entry.path();
            let Some(filename) = path.file_name().and_then(|f| f.to_str()) else {
                continue;
            };
            let Some(&program) = wanted.get(filename) else {
                continue;
            };

            let mut has_riscv32im = false;
            let mut has_release = false;
            let mut has_docker = false;
            let mut depth = 0usize;
            let mut prev_was_riscv32im = false;
            for component in path.components() {
                if let std::path::Component::Normal(name) = component {
                    depth += 1;
                    let name = name.to_str().unwrap_or_default();
                    let is_riscv32im = name.starts_with("riscv32im");
                    has_riscv32im |= is_riscv32im;
                    has_release |= name == "release";
                    // Only the segment immediately below the target triple —
                    // see the ranking notes on this function.
                    has_docker |= name == "docker" && prev_was_riscv32im;
                    prev_was_riscv32im = is_riscv32im;
                }
            }
            if !has_riscv32im {
                continue;
            }

            if has_docker && *root != docker_root {
                demoted_docker.push((program.to_string(), path.to_path_buf()));
            }
            let bucket = if has_docker && *root == docker_root {
                &mut docker
            } else if has_release {
                &mut release
            } else {
                &mut debug_fallback
            };
            match bucket.get(program) {
                Some((existing_depth, _)) if *existing_depth <= depth => {}
                _ => {
                    bucket.insert(program.to_string(), (depth, path.to_path_buf()));
                }
            }
        }
    }

    let mut out = HashMap::new();
    for (program, (_, path)) in docker {
        out.insert(program, path);
    }
    for (program, (_, path)) in release {
        out.entry(program).or_insert(path);
    }
    for (program, (_, path)) in debug_fallback {
        out.entry(program).or_insert(path);
    }
    Discovery {
        chosen: out,
        demoted_docker,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn lookup(root: &Path, program: &str) -> Option<PathBuf> {
        lookup_owned(root, program, crate::constants::GUEST_DOCKER_TARGET_DIR)
    }

    fn lookup_owned(root: &Path, program: &str, docker_root: &str) -> Option<PathBuf> {
        discover_program_binaries(root, &[program.to_string()], docker_root).remove(program)
    }

    #[test]
    fn finds_binary_in_methods_target_layout() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp
            .path()
            .join("methods/target/some_crate/riscv32im-risc0-zkvm-elf/release");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("my_program.bin"), b"fake").unwrap();

        let result = lookup(tmp.path(), "my_program").unwrap();
        assert!(result.ends_with("my_program.bin"));
    }

    /// `cargo risczero build` (spel projects, via `make build`) writes the
    /// Docker-reproducible guest under `guest/target/<triple>/docker/`.
    /// That is the binary whose ImageID *is* the ProgramId, so discovery has to
    /// find it — neither the root nor the `docker` component existed before.
    #[test]
    fn finds_binary_in_spel_docker_layout() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp
            .path()
            .join("guest/target/riscv32im-risc0-zkvm-elf/docker");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("my_program.bin"), b"fake").unwrap();

        let result = lookup_owned(tmp.path(), "my_program", SPEL_GUEST_TARGET_DIR)
            .expect("the cargo-risczero docker layout must be discoverable");
        assert!(result.ends_with("my_program.bin"));
    }

    /// `docker/` is the reproducible build, so it must rank with `release/`
    /// rather than as a debug fallback: given both, neither may be discarded
    /// and the one that wins must not be the debug build.
    #[test]
    fn spel_docker_binary_outranks_a_debug_build() {
        let tmp = TempDir::new().unwrap();
        let docker_dir = tmp
            .path()
            .join("guest/target/riscv32im-risc0-zkvm-elf/docker");
        let debug_dir = tmp
            .path()
            .join("methods/target/x/riscv32im-risc0-zkvm-elf/debug");
        fs::create_dir_all(&docker_dir).unwrap();
        fs::create_dir_all(&debug_dir).unwrap();
        fs::write(docker_dir.join("my_program.bin"), b"docker").unwrap();
        fs::write(debug_dir.join("my_program.bin"), b"debug").unwrap();

        let result = lookup_owned(tmp.path(), "my_program", SPEL_GUEST_TARGET_DIR).unwrap();
        assert_eq!(
            fs::read(&result).unwrap(),
            b"docker",
            "the docker build is release-grade and must win over debug"
        );
    }

    /// Scaffold a minimal project of `kind` at `root`, loaded through the same
    /// path the CLI uses, so the kind-to-root mapping is what is under test.
    fn project_of_kind(root: &Path, kind: &str) -> Project {
        fs::write(
            root.join("scaffold.toml"),
            format!(
                "[scaffold]\nversion = \"0.3.0\"\n\n[repos.lez]\nsource = \"https://example.invalid/lez.git\"\npin = \"p\"\n\n\
                 [repos.spel]\nsource = \"https://example.invalid/spel.git\"\npin = \"p\"\n\n[wallet]\nhome_dir = \".scaffold/wallet\"\n\n\
                 [framework]\nkind = \"{kind}\"\nversion = \"0.1.0\"\n\n[framework.idl]\n\
                 spec = \"lssa-idl/0.1.0\"\npath = \"idl\"\n"
            ),
        )
        .unwrap();
        crate::project::load_project_at(root).unwrap()
    }

    /// The ranking rule above is only half the fix: which root a project
    /// *owns* is decided by `owned_docker_root` from `framework.kind`, and
    /// swapping that mapping reintroduces the stale-ELF deploy for default
    /// projects. Drive it end to end through `discover_project_binaries` on
    /// one tree holding a fresh `release/` build, a `docker/` artefact in
    /// each candidate root, and a different payload in each.
    #[test]
    fn project_kind_decides_which_docker_root_outranks_a_fresh_release() {
        let tmp = TempDir::new().unwrap();
        let plant = |rel: &str, bytes: &[u8]| {
            let dir = tmp.path().join(rel);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("my_program.bin"), bytes).unwrap();
        };
        plant(
            "target/riscv-guest/m/g/riscv32im-risc0-zkvm-elf/release",
            b"fresh-release",
        );
        plant(
            "guest/target/riscv32im-risc0-zkvm-elf/docker",
            b"spel-make-build",
        );
        let programs = ["my_program".to_string()];

        let default = project_of_kind(tmp.path(), "default");
        assert_eq!(
            owned_docker_root(&default),
            crate::constants::GUEST_DOCKER_TARGET_DIR
        );
        let picked = discover_project_binaries(&default, &programs)
            .remove("my_program")
            .unwrap();
        assert_eq!(
            fs::read(&picked).unwrap(),
            b"fresh-release",
            "a default project must not ship a docker/ leftover from guest/target: {}",
            picked.display()
        );

        let spel = project_of_kind(tmp.path(), FRAMEWORK_KIND_SPEL);
        assert_eq!(owned_docker_root(&spel), SPEL_GUEST_TARGET_DIR);
        let picked = discover_project_binaries(&spel, &programs)
            .remove("my_program")
            .unwrap();
        assert_eq!(
            fs::read(&picked).unwrap(),
            b"spel-make-build",
            "a spel project must ship its make build output: {}",
            picked.display()
        );

        // The demoted artefact is named for the default project, not the spel one.
        let ignored = ignored_docker_artifacts(&default, &programs);
        assert_eq!(ignored.len(), 1, "{ignored:?}");
        assert!(ignored[0]
            .1
            .starts_with(tmp.path().join(SPEL_GUEST_TARGET_DIR)));
        assert!(ignored_docker_artifacts(&spel, &programs).is_empty());

        // `embed_methods()` under `RISC0_USE_DOCKER=1` nests the triple under
        // `<pkg>/<guest>/` in `target/riscv-guest`. Discovery demotes that
        // too, so the note must name it as well.
        plant(
            "target/riscv-guest/m/g/riscv32im-risc0-zkvm-elf/docker",
            b"embed-methods-docker",
        );
        let ignored = ignored_docker_artifacts(&default, &programs);
        assert_eq!(ignored.len(), 2, "{ignored:?}");
        assert!(ignored
            .iter()
            .any(|(_, p)| p.ends_with("m/g/riscv32im-risc0-zkvm-elf/docker/my_program.bin")));
        let picked = discover_project_binaries(&default, &programs)
            .remove("my_program")
            .unwrap();
        assert_eq!(fs::read(&picked).unwrap(), b"fresh-release");

        // And the default project's own deterministic tree does win for it.
        plant(
            &format!(
                "{}/riscv32im-risc0-zkvm-elf/docker",
                crate::constants::GUEST_DOCKER_TARGET_DIR
            ),
            b"scaffold-docker",
        );
        let picked = discover_project_binaries(&default, &programs)
            .remove("my_program")
            .unwrap();
        assert_eq!(fs::read(&picked).unwrap(), b"scaffold-docker");
    }

    /// A `docker/`-shaped artefact outside the root scaffold owns for the
    /// project kind is never cleared by `lgs build`, so it must not outrank a
    /// fresh `release/` build — otherwise one hand-run `cargo risczero build`
    /// in a default project makes every later deploy ship that stale ELF.
    /// Checked in both directions: each kind's owned root must not leak the
    /// top rank to the other kind's root.
    #[test]
    fn docker_output_in_an_unowned_root_does_not_beat_a_fresh_release() {
        let tmp = TempDir::new().unwrap();
        let stale_spel_style = tmp
            .path()
            .join("guest/target/riscv32im-risc0-zkvm-elf/docker");
        let stale_scaffold_docker = tmp
            .path()
            .join(crate::constants::GUEST_DOCKER_TARGET_DIR)
            .join("riscv32im-risc0-zkvm-elf/docker");
        let fresh = tmp
            .path()
            .join("target/riscv-guest/m/g/riscv32im-risc0-zkvm-elf/release");
        for dir in [&stale_spel_style, &stale_scaffold_docker, &fresh] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(stale_spel_style.join("my_program.bin"), b"stale-spel").unwrap();
        fs::write(fresh.join("my_program.bin"), b"fresh").unwrap();

        // Default project: only the scaffold-owned docker tree is trusted.
        let result = lookup(tmp.path(), "my_program").unwrap();
        assert_eq!(
            fs::read(&result).unwrap(),
            b"fresh",
            "got {}",
            result.display()
        );

        // Spel project: `target/riscv-guest-docker` is not its build output.
        fs::remove_file(stale_spel_style.join("my_program.bin")).unwrap();
        fs::write(
            stale_scaffold_docker.join("my_program.bin"),
            b"stale-docker",
        )
        .unwrap();
        let result = lookup_owned(tmp.path(), "my_program", SPEL_GUEST_TARGET_DIR).unwrap();
        assert_eq!(
            fs::read(&result).unwrap(),
            b"fresh",
            "got {}",
            result.display()
        );
    }

    /// Regression test for issue #59: a project named anything other than
    /// the scaffold template (`example_program_deployment`) places its guest
    /// binaries under `target/riscv-guest/<project>_methods/<project>_programs/...`.
    /// Before this PR, deploy hardcoded the template name and could never
    /// find these binaries.
    #[test]
    fn finds_binary_for_renamed_project_in_riscv_guest_layout() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join(
            "target/riscv-guest/my_app_methods/my_app_programs/riscv32im-risc0-zkvm-elf/release",
        );
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("foo.bin"), b"fake").unwrap();

        let result = lookup(tmp.path(), "foo").unwrap();
        assert!(result.ends_with("foo.bin"));
        assert!(result
            .components()
            .any(|c| c.as_os_str() == "my_app_methods"));
    }

    #[test]
    fn returns_none_when_no_search_roots_exist() {
        let tmp = TempDir::new().unwrap();
        assert!(lookup(tmp.path(), "my_program").is_none());
    }

    #[test]
    fn returns_none_when_no_matching_bin() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp
            .path()
            .join("methods/target/some_crate/riscv32im-risc0-zkvm-elf/release");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("other_program.bin"), b"fake").unwrap();

        assert!(lookup(tmp.path(), "my_program").is_none());
    }

    #[test]
    fn ignores_non_riscv32im_paths() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp
            .path()
            .join("methods/target/some_crate/x86_64-unknown-linux/release");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("my_program.bin"), b"fake").unwrap();

        assert!(lookup(tmp.path(), "my_program").is_none());
    }

    #[test]
    fn rejects_path_traversal_in_program_name() {
        let tmp = TempDir::new().unwrap();
        assert!(lookup(tmp.path(), "../etc/passwd").is_none());
        assert!(lookup(tmp.path(), "foo/../bar").is_none());
    }

    #[test]
    fn rejects_overlong_program_name() {
        let tmp = TempDir::new().unwrap();
        let long_name = "a".repeat(200);
        assert!(lookup(tmp.path(), &long_name).is_none());
    }

    #[test]
    fn prefers_release_over_debug() {
        let tmp = TempDir::new().unwrap();
        let debug_dir = tmp
            .path()
            .join("methods/target/some_crate/riscv32im-risc0-zkvm-elf/debug");
        let release_dir = tmp
            .path()
            .join("methods/target/some_crate/riscv32im-risc0-zkvm-elf/release");
        fs::create_dir_all(&debug_dir).unwrap();
        fs::create_dir_all(&release_dir).unwrap();
        fs::write(debug_dir.join("my_program.bin"), b"debug").unwrap();
        fs::write(release_dir.join("my_program.bin"), b"release").unwrap();

        let result = lookup(tmp.path(), "my_program").unwrap();
        assert!(result.components().any(|c| c.as_os_str() == "release"));
    }

    /// The deterministic build's artefact must win over a host-toolchain
    /// `release/` one: they have different bytes, and therefore different
    /// `program_id`s, so silently picking either would make deploy
    /// unpredictable (scaffold#259).
    #[test]
    fn prefers_deterministic_docker_output_over_local_release() {
        let tmp = TempDir::new().unwrap();
        let release_dir = tmp.path().join(
            "target/riscv-guest/my_app_methods/my_app_programs/riscv32im-risc0-zkvm-elf/release",
        );
        let docker_dir = tmp
            .path()
            .join(crate::constants::GUEST_DOCKER_TARGET_DIR)
            .join("riscv32im-risc0-zkvm-elf/docker");
        fs::create_dir_all(&release_dir).unwrap();
        fs::create_dir_all(&docker_dir).unwrap();
        fs::write(release_dir.join("my_program.bin"), b"local").unwrap();
        fs::write(docker_dir.join("my_program.bin"), b"deterministic").unwrap();

        let result = lookup(tmp.path(), "my_program").unwrap();
        assert!(
            result.components().any(|c| c.as_os_str() == "docker"),
            "expected the docker artefact, got {}",
            result.display()
        );
    }

    /// A guest package named `docker` lives *above* the target triple in the
    /// `embed_methods()` layout, so it must not be mistaken for deterministic
    /// output and promoted over a real one.
    #[test]
    fn docker_named_crate_is_not_mistaken_for_deterministic_output() {
        let tmp = TempDir::new().unwrap();
        let release_dir = tmp
            .path()
            .join("target/riscv-guest/docker/docker/riscv32im-risc0-zkvm-elf/release");
        fs::create_dir_all(&release_dir).unwrap();
        fs::write(release_dir.join("my_program.bin"), b"local").unwrap();

        let docker_dir = tmp
            .path()
            .join(crate::constants::GUEST_DOCKER_TARGET_DIR)
            .join("riscv32im-risc0-zkvm-elf/docker");
        fs::create_dir_all(&docker_dir).unwrap();
        fs::write(docker_dir.join("my_program.bin"), b"deterministic").unwrap();

        let result = lookup(tmp.path(), "my_program").unwrap();
        assert_eq!(
            fs::read(&result).unwrap(),
            b"deterministic",
            "a crate named `docker` must not outrank the real deterministic \
             artefact; got {}",
            result.display()
        );
    }

    #[test]
    fn finds_binary_in_deterministic_docker_layout() {
        let tmp = TempDir::new().unwrap();
        let docker_dir = tmp
            .path()
            .join(crate::constants::GUEST_DOCKER_TARGET_DIR)
            .join("riscv32im-risc0-zkvm-elf/docker");
        fs::create_dir_all(&docker_dir).unwrap();
        fs::write(docker_dir.join("my_program.bin"), b"deterministic").unwrap();

        let result = lookup(tmp.path(), "my_program").unwrap();
        assert!(result.ends_with("my_program.bin"));
    }

    #[test]
    fn falls_back_to_debug_when_only_debug_exists() {
        let tmp = TempDir::new().unwrap();
        let debug_dir = tmp
            .path()
            .join("methods/target/some_crate/riscv32im-risc0-zkvm-elf/debug");
        fs::create_dir_all(&debug_dir).unwrap();
        fs::write(debug_dir.join("my_program.bin"), b"debug").unwrap();

        let result = lookup(tmp.path(), "my_program").unwrap();
        assert!(result.components().any(|c| c.as_os_str() == "debug"));
    }

    #[test]
    fn rejects_substring_only_riscv32im_components() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("methods/target/not-riscv32im-foo/release");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("my_program.bin"), b"fake").unwrap();

        assert!(lookup(tmp.path(), "my_program").is_none());
    }

    #[test]
    fn discover_handles_multiple_programs_in_one_walk() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(
            "target/riscv-guest/my_app_methods/my_app_programs/riscv32im-risc0-zkvm-elf/release",
        );
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("foo.bin"), b"a").unwrap();
        fs::write(dir.join("bar.bin"), b"b").unwrap();

        let map = discover_program_binaries(
            tmp.path(),
            &["foo".to_string(), "bar".to_string(), "missing".to_string()],
            crate::constants::GUEST_DOCKER_TARGET_DIR,
        );
        assert!(map.get("foo").unwrap().ends_with("foo.bin"));
        assert!(map.get("bar").unwrap().ends_with("bar.bin"));
        assert!(!map.contains_key("missing"));
    }

    /// `summarize_command_failure` only strips trailing whitespace; raw
    /// wallet stderr can carry tabs, embedded newlines, ANSI color
    /// sequences, and other control bytes. The hand-rolled JSON encoder
    /// previously embedded those verbatim, producing invalid JSON per
    /// RFC 8259 (control chars must be `\uXXXX`-escaped). Going through
    /// `serde_json` here is a contract: the renderer's output must always
    /// round-trip through `serde_json::from_str`.
    #[test]
    fn render_deploy_result_json_escapes_control_chars_and_ansi() {
        let nasty = "wallet error\tline2\nbacktrace:\x1b[31m  at \x00 fn\x1b[0m  ".to_string();
        let result = DeployResult {
            program: "alpha".to_string(),
            status: DeployStatus::Failed,
            detail: nasty.clone(),
            tx: None,
            program_id: None,
        };
        let value = render_deploy_result_json(&result);
        let serialized = serde_json::to_string(&value).expect("serialize");
        // The serialized form must parse back as valid JSON…
        let parsed: serde_json::Value =
            serde_json::from_str(&serialized).expect("must round-trip as valid JSON");
        // …with the original raw bytes preserved in the `error` string
        // (serde_json escapes them on the wire and decodes back to the
        // original on parse).
        assert_eq!(
            parsed
                .get("error")
                .and_then(|v| v.as_str())
                .expect("error field"),
            nasty
        );
        assert_eq!(
            parsed.get("status").and_then(|v| v.as_str()),
            Some("failed")
        );
        assert_eq!(
            parsed.get("program").and_then(|v| v.as_str()),
            Some("alpha")
        );
    }
}
