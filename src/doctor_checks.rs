use std::fs;
use std::path::Path;
use std::path::PathBuf;

use crate::commands::build::{probe_within, ProbeOutcome, CONTAINER_INFO_TIMEOUT};
use crate::constants::DEFAULT_LEZ;
use crate::model::{BuildConfig, CheckRow, CheckStatus};
use crate::process::{port_open, which};
use crate::repo::{git_clean, git_head_sha};

pub(crate) fn check_binary(binary: &str, required: bool) -> CheckRow {
    if let Some(path) = which(binary) {
        CheckRow {
            status: CheckStatus::Pass,
            name: format!("tool {binary}"),
            detail: format!("found {}", path.display()),
            remediation: None,
        }
    } else {
        CheckRow {
            status: if required {
                CheckStatus::Fail
            } else {
                CheckStatus::Warn
            },
            name: format!("tool {binary}"),
            detail: "not found on PATH".to_string(),
            remediation: Some(match binary {
                "wallet" => "Run `cargo install --path wallet --force`".to_string(),
                _ => format!("Install `{binary}`"),
            }),
        }
    }
}

/// The LEZ wallet links against libpcsclite (keycard support), so a missing
/// PCSC dev package breaks `setup` deep inside a cargo build, with a
/// `pcsc-sys` link error that says nothing about scaffold. Surface it here
/// instead. macOS ships PCSC in the system frameworks, so only probe on Linux.
pub(crate) fn check_pcsc_library() -> CheckRow {
    if !cfg!(target_os = "linux") {
        return CheckRow {
            status: CheckStatus::Pass,
            name: "PCSC library".to_string(),
            detail: "not required on this platform".to_string(),
            remediation: None,
        };
    }
    let found = which("pkg-config").is_some_and(|pkg_config| {
        std::process::Command::new(pkg_config)
            .args(["--exists", "libpcsclite"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    });
    if found {
        CheckRow {
            status: CheckStatus::Pass,
            name: "PCSC library".to_string(),
            detail: "pkg-config found libpcsclite".to_string(),
            remediation: None,
        }
    } else {
        CheckRow {
            status: CheckStatus::Warn,
            name: "PCSC library".to_string(),
            detail: "pkg-config could not find libpcsclite; building the LEZ wallet will fail with `Could not find a PCSC library`".to_string(),
            remediation: Some(
                "Install the PCSC headers: `sudo apt install pkgconf libpcsclite-dev` \
                 (Fedora: `pkgconf pcsc-lite-devel`, Arch: `pkgconf pcsclite`)"
                    .to_string(),
            ),
        }
    }
}

/// `cargo risczero`, the guest-build driver for spel projects.
pub(crate) fn check_cargo_risczero() -> CheckRow {
    match which("cargo-risczero") {
        Some(path) => CheckRow {
            status: CheckStatus::Pass,
            name: "cargo-risczero".to_string(),
            detail: format!("found {}", path.display()),
            remediation: None,
        },
        None => CheckRow {
            status: CheckStatus::Warn,
            name: "cargo-risczero".to_string(),
            detail: "not found on PATH; `make build` will fail with `no such command: risczero`"
                .to_string(),
            remediation: Some(
                "Install it with rzup: `curl -L https://risc0.com/install | bash` then \
                 `rzup install cargo-risczero 3.0.5`"
                    .to_string(),
            ),
        },
    }
}

/// The container runtime row, plus how `docker info` answered when docker is the
/// selected runtime (`None` otherwise). `doctor` hands that answer to
/// [`check_guest_build`], so one run waits out at most one timeout and the two
/// rows agree. It is passed down as a value and never stored: a later `doctor`
/// run, or any other caller, probes again.
pub(crate) fn check_container_runtime() -> (CheckRow, Option<ProbeOutcome>) {
    let docker = which("docker");
    let podman = which("podman");
    // A binary on PATH is not a working runtime. Every spel guest build goes
    // through `cargo risczero build`, which needs the daemon, so a stopped
    // daemon otherwise gives a clean `doctor` and a failing `build`.
    let selected = docker.as_ref().or(podman.as_ref());
    let outcome = selected.map_or(ProbeOutcome::Ok, |bin| daemon_probe(bin));
    let remote_var = selected.and_then(|bin| remote_host_var(bin));
    let docker_outcome = docker.is_some().then_some(outcome);
    let row = container_runtime_row(docker, podman, outcome, remote_var);
    (row, docker_outcome)
}

/// A project that opted into `[build].guest = "local"` builds its guests with the host
/// toolchain, so a missing or stopped container runtime cannot affect it. The row is still
/// shown, with what was found, but it must not warn that "guest builds will fail".
/// Not for spel projects: they build through `make build` (Docker) whatever `[build]` says.
pub(crate) fn relax_container_runtime_for_local_guests(mut row: CheckRow) -> CheckRow {
    if matches!(row.status, CheckStatus::Warn) {
        row.status = CheckStatus::Pass;
        row.detail = format!(
            "not needed with [build].guest = \"local\" ({})",
            row.detail.replace("; guest builds will fail", "")
        );
        row.remediation = None;
    }
    row
}

fn is_docker(bin: &Path) -> bool {
    bin.file_name().is_some_and(|name| name == "docker")
}

/// How the runtime's daemon answered `info`, probed at the exact path `which`
/// found, so the row and the probe talk about the same binary.
fn daemon_probe(bin: &Path) -> ProbeOutcome {
    daemon_probe_within(bin, CONTAINER_INFO_TIMEOUT)
}

fn daemon_probe_within(bin: &Path, timeout: std::time::Duration) -> ProbeOutcome {
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("info");
    probe_within(cmd, timeout)
}

/// Name of the environment variable that points this runtime at a remote
/// daemon, if it is set. Only the name is ever reported: the value can carry
/// credentials, and `lgs report` output gets pasted into issues.
fn remote_host_var(bin: &Path) -> Option<&'static str> {
    let name = if is_docker(bin) {
        "DOCKER_HOST"
    } else {
        "CONTAINER_HOST"
    };
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(|_| name)
}

fn container_runtime_row(
    docker: Option<PathBuf>,
    podman: Option<PathBuf>,
    outcome: ProbeOutcome,
    remote_var: Option<&str>,
) -> CheckRow {
    if let Some(path) = docker.as_ref().or(podman.as_ref()) {
        if outcome != ProbeOutcome::Ok {
            let name = if docker.is_some() { "docker" } else { "podman" };
            let detail = if outcome == ProbeOutcome::TimedOut {
                format!(
                    "found {name} at {} but `{name} info` did not answer within {}s; guest builds will fail",
                    path.display(),
                    CONTAINER_INFO_TIMEOUT.as_secs()
                )
            } else {
                format!(
                    "found {name} at {} but its daemon is not responding; guest builds will fail",
                    path.display()
                )
            };
            let remediation = match remote_var {
                Some(var) => format!(
                    "`{var}` is set, so {name} talks to a remote daemon that is down or unreachable: fix that connection, or unset `{var}` to use the local daemon, then re-run `logos-scaffold doctor`"
                ),
                None => format!(
                    "Start the {name} daemon (e.g. `sudo systemctl start {name}`) and re-run `logos-scaffold doctor`"
                ),
            };
            return CheckRow {
                status: CheckStatus::Warn,
                name: "container runtime".to_string(),
                detail,
                remediation: Some(remediation),
            };
        }
    }
    match (docker, podman) {
        (Some(path), _) => CheckRow {
            status: CheckStatus::Pass,
            name: "container runtime".to_string(),
            detail: format!("found docker at {}", path.display()),
            remediation: None,
        },
        (None, Some(path)) => CheckRow {
            status: CheckStatus::Pass,
            name: "container runtime".to_string(),
            detail: format!("found podman at {}", path.display()),
            remediation: None,
        },
        (None, None) => CheckRow {
            status: CheckStatus::Warn,
            name: "container runtime".to_string(),
            detail: "neither docker nor podman found on PATH".to_string(),
            remediation: Some(
                "Install Docker or Podman (required for guest builds that use risc0 tooling)"
                    .to_string(),
            ),
        },
    }
}

/// Report the guest-build strategy, and — in `docker` mode — whether the
/// toolchain that mode needs is actually present. `docker` is the default, so
/// a project that cannot run it is a FAIL, not a WARN: `lgs build` will
/// refuse, and the fix is a one-line install (or an explicit `local` opt-out).
pub(crate) fn check_guest_build(
    build: &BuildConfig,
    docker_probe: Option<ProbeOutcome>,
) -> CheckRow {
    let missing: Vec<&str> = ["cargo-risczero", "docker"]
        .into_iter()
        .filter(|tool| which(tool).is_none())
        .collect();
    let outcome = guest_probe_outcome(
        build.guest.is_deterministic(),
        &missing,
        docker_probe,
        crate::commands::build::docker_daemon_probe,
    );
    let remote_var = remote_host_var(Path::new("docker"));
    guest_build_row(build, &missing, outcome, remote_var)
}

/// The `docker info` answer the `guest build` row reports. It is only worth
/// asking when the mode needs docker and the tools are there. `doctor` has
/// usually asked already for the container runtime row, so it passes that
/// answer down instead of waiting out a second timeout. Nothing is remembered
/// between calls: with no answer passed in, this asks again.
fn guest_probe_outcome(
    deterministic: bool,
    missing: &[&str],
    docker_probe: Option<ProbeOutcome>,
    ask: impl FnOnce() -> ProbeOutcome,
) -> ProbeOutcome {
    if !deterministic || !missing.is_empty() {
        return ProbeOutcome::Ok;
    }
    docker_probe.unwrap_or_else(ask)
}

/// Split from [`check_guest_build`] so the row shape is testable without
/// depending on what happens to be installed on the test machine.
fn guest_build_row(
    build: &BuildConfig,
    missing: &[&str],
    outcome: ProbeOutcome,
    remote_var: Option<&str>,
) -> CheckRow {
    if !build.guest.is_deterministic() {
        return CheckRow {
            status: CheckStatus::Pass,
            name: "guest build".to_string(),
            detail: "local — host risc0 toolchain (opted in via [build].guest); program_id is \
                     not reproducible across machines. Remove the setting or use \"docker\" \
                     for reproducible builds."
                .to_string(),
            remediation: None,
        };
    }

    // The pinned tag is reported on both branches: it is the value that makes
    // `program_id` reproducible, so it belongs in the diagnostic whether or
    // not this machine can currently run the build.
    if missing.is_empty() && outcome != ProbeOutcome::Ok {
        CheckRow {
            status: CheckStatus::Fail,
            name: "guest build".to_string(),
            detail: format!(
                "docker (risczero/risc0-guest-builder:{}) — {}",
                build.risc0_docker_tag,
                if outcome == ProbeOutcome::TimedOut {
                    format!(
                        "`docker info` did not answer within {}s",
                        CONTAINER_INFO_TIMEOUT.as_secs()
                    )
                } else {
                    "Docker daemon not running (`docker info` failed)".to_string()
                }
            ),
            remediation: Some(match remote_var {
                Some(var) => format!(
                    "`{var}` is set, so docker talks to a remote daemon that is down or unreachable: \
                     fix that connection, or unset `{var}` to use the local daemon. Or set \
                     [build].guest = \"local\" in scaffold.toml (non-reproducible program_id)"
                ),
                None => "Start Docker, or set [build].guest = \"local\" in scaffold.toml \
                         (non-reproducible program_id)"
                    .to_string(),
            }),
        }
    } else if missing.is_empty() {
        CheckRow {
            status: CheckStatus::Pass,
            name: "guest build".to_string(),
            detail: format!(
                "docker — reproducible via risczero/risc0-guest-builder:{}",
                build.risc0_docker_tag
            ),
            remediation: None,
        }
    } else {
        CheckRow {
            status: CheckStatus::Fail,
            name: "guest build".to_string(),
            detail: format!(
                "docker (risczero/risc0-guest-builder:{}) — {} not found on PATH",
                build.risc0_docker_tag,
                missing.join(" and ")
            ),
            remediation: Some(
                "Install Docker and run `rzup install cargo-risczero` (a separate component \
                 from `rzup install rust`), or set [build].guest = \"local\" in scaffold.toml \
                 (non-reproducible program_id)"
                    .to_string(),
            ),
        }
    }
}

pub(crate) fn check_repo(name: &str, path: &Path, pin: &str) -> CheckRow {
    if !path.exists() {
        return CheckRow {
            status: CheckStatus::Fail,
            name: format!("repo {name}"),
            detail: format!("missing {}", path.display()),
            remediation: Some("Run `logos-scaffold setup`".to_string()),
        };
    }

    match git_head_sha(path) {
        Ok(head) => {
            let mut status = if head == pin {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            };

            let mut detail = format!("pin={pin}, head={head}");
            if let Ok(clean) = git_clean(path) {
                if !clean {
                    if status == CheckStatus::Pass {
                        status = CheckStatus::Warn;
                    }
                    detail.push_str("; working tree dirty");
                }
            }

            CheckRow {
                status,
                name: format!("repo {name}"),
                detail,
                remediation: if status == CheckStatus::Fail {
                    Some("Run `logos-scaffold setup`".to_string())
                } else {
                    None
                },
            }
        }
        Err(err) => CheckRow {
            status: CheckStatus::Fail,
            name: format!("repo {name}"),
            detail: err.to_string(),
            remediation: Some("Ensure repo path is valid git repository".to_string()),
        },
    }
}

pub(crate) fn check_path(name: &str, path: &Path, remediation: &str) -> CheckRow {
    if path.exists() {
        CheckRow {
            status: CheckStatus::Pass,
            name: name.to_string(),
            detail: format!("found {}", path.display()),
            remediation: None,
        }
    } else {
        CheckRow {
            status: CheckStatus::Fail,
            name: name.to_string(),
            detail: format!("missing {}", path.display()),
            remediation: Some(remediation.to_string()),
        }
    }
}

pub(crate) fn check_port_warn(name: &str, addr: &str, remediation: &str) -> CheckRow {
    if port_open(addr) {
        CheckRow {
            status: CheckStatus::Pass,
            name: name.to_string(),
            detail: format!("{addr} reachable"),
            remediation: None,
        }
    } else {
        CheckRow {
            status: CheckStatus::Warn,
            name: name.to_string(),
            detail: format!("{addr} not reachable"),
            remediation: Some(remediation.to_string()),
        }
    }
}

pub(crate) fn check_standalone_support(lez_path: &Path) -> CheckRow {
    // Probe both LEZ repo layouts: flat (v0.1.x, `sequencer/...`) and nested
    // (v0.2.0+, `lez/sequencer/...`).
    let files = [
        lez_path.join("Cargo.toml"),
        lez_path.join("sequencer/service/Cargo.toml"),
        lez_path.join("lez/sequencer/service/Cargo.toml"),
        lez_path.join("README.md"),
    ];

    for path in files {
        if let Ok(text) = fs::read_to_string(path) {
            if text.contains("standalone") {
                return CheckRow {
                    status: CheckStatus::Pass,
                    name: "standalone support marker".to_string(),
                    detail: "found `standalone` marker in lez repository".to_string(),
                    remediation: None,
                };
            }
        }
    }

    CheckRow {
        status: CheckStatus::Fail,
        name: "standalone support marker".to_string(),
        detail: "could not find `standalone` marker in lez repo".to_string(),
        remediation: Some(format!(
            "Use a logos-execution-zone source that contains standalone mode and pin {}",
            DEFAULT_LEZ.sha
        )),
    }
}

pub(crate) fn print_rows(rows: &[CheckRow]) {
    println!("STATUS | CHECK | DETAILS");
    println!("-------|-------|--------");

    for row in rows {
        let status = match row.status {
            CheckStatus::Pass => "PASS",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
        };
        println!("{status} | {} | {}", row.name, one_line(&row.detail));
        if matches!(row.status, CheckStatus::Warn | CheckStatus::Fail) {
            if let Some(remediation) = &row.remediation {
                println!("  remediation: {remediation}");
            }
        }
    }
}

pub(crate) fn one_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

#[cfg(test)]
mod tests {
    use crate::commands::build::ProbeOutcome;
    use std::path::PathBuf;

    use crate::model::CheckStatus;
    use std::fs;
    use tempfile::tempdir;

    use super::{
        check_standalone_support, container_runtime_row, guest_build_row,
        relax_container_runtime_for_local_guests,
    };
    use crate::model::{BuildConfig, GuestBuildMode};

    #[test]
    fn guest_build_row_reports_local_mode_as_pass_and_says_why_it_is_not_reproducible() {
        let row = guest_build_row(
            &BuildConfig {
                guest: GuestBuildMode::Local,
                ..BuildConfig::default()
            },
            &[],
            ProbeOutcome::Ok,
            None,
        );
        assert_eq!(row.status, CheckStatus::Pass);
        assert!(row.detail.starts_with("local"), "got: {}", row.detail);
        assert!(
            row.detail.contains("not reproducible"),
            "the local row is the only place doctor can say this; got: {}",
            row.detail
        );
    }

    #[test]
    fn guest_build_row_reports_the_pinned_tag_in_docker_mode() {
        let build = BuildConfig {
            guest: GuestBuildMode::Docker,
            risc0_docker_tag: "r0.1.91.1".to_string(),
        };
        let row = guest_build_row(&build, &[], ProbeOutcome::Ok, None);
        assert_eq!(row.status, CheckStatus::Pass);
        assert!(
            row.detail.contains("risc0-guest-builder:r0.1.91.1"),
            "got: {}",
            row.detail
        );
    }

    /// A project pinned to deterministic builds on a machine that cannot run
    /// them fails, not warns: `lgs build` refuses outright, so a WARN would
    /// under-report.
    #[test]
    fn guest_build_row_fails_when_docker_mode_lacks_its_toolchain() {
        let build = BuildConfig {
            guest: GuestBuildMode::Docker,
            ..BuildConfig::default()
        };
        let row = guest_build_row(
            &build,
            &["cargo-risczero", "docker"],
            ProbeOutcome::Ok,
            None,
        );
        assert_eq!(row.status, CheckStatus::Fail);
        assert!(row.detail.contains("cargo-risczero and docker"));
        // The pin is reported even when the build cannot run — see the
        // comment in `guest_build_row`.
        assert!(
            row.detail.contains(&format!(
                "risc0-guest-builder:{}",
                crate::constants::DEFAULT_RISC0_DOCKER_TAG
            )),
            "got: {}",
            row.detail
        );
        assert!(row.remediation.is_some());
    }

    /// Tools on PATH but no daemon: `lgs build` refuses at `docker info`, so
    /// doctor must not report the default build as ready.
    #[test]
    fn guest_build_row_fails_when_docker_daemon_is_down() {
        let build = BuildConfig {
            guest: GuestBuildMode::Docker,
            ..BuildConfig::default()
        };
        let row = guest_build_row(&build, &[], ProbeOutcome::Failed, None);
        assert_eq!(row.status, CheckStatus::Fail);
        assert!(
            row.detail.contains("daemon not running"),
            "got: {}",
            row.detail
        );
        assert!(
            row.detail.contains("risc0-guest-builder:"),
            "got: {}",
            row.detail
        );
        assert!(row.remediation.is_some());

        let local = BuildConfig {
            guest: GuestBuildMode::Local,
            ..BuildConfig::default()
        };
        assert_eq!(
            guest_build_row(&local, &[], ProbeOutcome::Failed, None).status,
            CheckStatus::Pass,
            "local mode never needs the daemon"
        );
    }

    #[test]
    fn daemon_probe_within_tells_a_hung_probe_from_a_failing_one() {
        use std::time::{Duration, Instant};

        let probe =
            |bin: &str, timeout| super::daemon_probe_within(std::path::Path::new(bin), timeout);
        let long = Duration::from_secs(5);
        assert_eq!(probe("true", long), ProbeOutcome::Ok);
        assert_eq!(probe("false", long), ProbeOutcome::Failed);
        assert_eq!(probe("/nonexistent/docker", long), ProbeOutcome::Failed);

        // `yes` never exits (it repeats its argument), standing in for a
        // `docker info` that hangs on an unreachable DOCKER_HOST.
        let started = Instant::now();
        assert_eq!(
            probe("yes", Duration::from_millis(200)),
            ProbeOutcome::TimedOut
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a hung probe must be cut off at the timeout"
        );
    }

    #[test]
    fn a_stopped_daemon_is_not_a_warning_for_a_project_that_builds_guests_locally() {
        let warn = container_runtime_row(
            Some(PathBuf::from("/usr/bin/docker")),
            None,
            ProbeOutcome::Failed,
            None,
        );
        assert!(matches!(warn.status, CheckStatus::Warn));
        let row = relax_container_runtime_for_local_guests(warn);
        assert_eq!(row.status, CheckStatus::Pass);
        assert!(
            row.detail
                .starts_with("not needed with [build].guest = \"local\""),
            "{}",
            row.detail
        );
        assert!(
            !row.detail.contains("guest builds will fail"),
            "false for this project: {}",
            row.detail
        );
        assert!(row.remediation.is_none());

        let missing = relax_container_runtime_for_local_guests(container_runtime_row(
            None,
            None,
            ProbeOutcome::Ok,
            None,
        ));
        assert_eq!(missing.status, CheckStatus::Pass);
        assert!(missing.detail.contains("neither docker nor podman"));

        // A healthy runtime row is left exactly as it was.
        let ok = container_runtime_row(
            Some(PathBuf::from("/usr/bin/docker")),
            None,
            ProbeOutcome::Ok,
            None,
        );
        let kept = relax_container_runtime_for_local_guests(ok.clone());
        assert_eq!(kept.detail, ok.detail);
    }

    #[test]
    fn container_runtime_row_reports_a_timeout_and_names_the_remote_host_var() {
        let row = container_runtime_row(
            Some(PathBuf::from("/usr/bin/docker")),
            None,
            ProbeOutcome::TimedOut,
            Some("DOCKER_HOST"),
        );
        assert!(matches!(row.status, crate::model::CheckStatus::Warn));
        assert!(
            row.detail.contains("did not answer within"),
            "{}",
            row.detail
        );
        let fix = row.remediation.as_deref().unwrap();
        assert!(fix.contains("DOCKER_HOST"), "{fix}");
        assert!(
            !fix.contains("systemctl"),
            "a local start cannot fix a remote daemon: {fix}"
        );
    }

    #[test]
    fn container_runtime_row_keeps_the_local_fix_when_no_remote_host_is_set() {
        let row = container_runtime_row(
            Some(PathBuf::from("/usr/bin/docker")),
            None,
            ProbeOutcome::Failed,
            None,
        );
        assert!(row.detail.contains("not responding"), "{}", row.detail);
        let fix = row.remediation.as_deref().unwrap();
        assert!(fix.contains("systemctl start docker"), "{fix}");
    }

    #[test]
    fn guest_build_row_names_a_timeout_instead_of_a_stopped_daemon() {
        let build = BuildConfig {
            guest: GuestBuildMode::Docker,
            ..BuildConfig::default()
        };
        let row = guest_build_row(&build, &[], ProbeOutcome::TimedOut, None);
        assert!(matches!(row.status, crate::model::CheckStatus::Fail));
        assert!(
            row.detail.contains("did not answer within"),
            "{}",
            row.detail
        );
        assert!(!row.detail.contains("not running"), "{}", row.detail);
    }

    #[test]
    fn guest_build_row_names_the_remote_host_var_instead_of_starting_docker() {
        let build = BuildConfig {
            guest: GuestBuildMode::Docker,
            ..BuildConfig::default()
        };
        let row = guest_build_row(&build, &[], ProbeOutcome::TimedOut, Some("DOCKER_HOST"));
        let fix = row.remediation.as_deref().unwrap();
        assert!(fix.contains("DOCKER_HOST"), "{fix}");
        assert!(!fix.contains("Start Docker"), "{fix}");
        assert!(
            fix.contains("[build].guest"),
            "the local-build alternative stays: {fix}"
        );

        let local = guest_build_row(&build, &[], ProbeOutcome::Failed, None);
        assert!(local
            .remediation
            .as_deref()
            .unwrap()
            .contains("Start Docker"));
    }

    #[test]
    fn guest_probe_outcome_uses_the_answer_passed_down_and_never_remembers_one() {
        let asked = std::cell::Cell::new(0u32);
        let ask = || {
            asked.set(asked.get() + 1);
            ProbeOutcome::Ok
        };
        let outcome = super::guest_probe_outcome;

        // `doctor` already asked for the runtime row: reuse that answer.
        assert_eq!(
            outcome(true, &[], Some(ProbeOutcome::TimedOut), ask),
            ProbeOutcome::TimedOut
        );
        assert_eq!(asked.get(), 0);

        // Nothing passed down: ask, and ask again on every call.
        assert_eq!(outcome(true, &[], None, ask), ProbeOutcome::Ok);
        assert_eq!(outcome(true, &[], None, ask), ProbeOutcome::Ok);
        assert_eq!(asked.get(), 2);

        // Local guest builds and missing tools never need the daemon.
        assert_eq!(outcome(false, &[], None, ask), ProbeOutcome::Ok);
        assert_eq!(outcome(true, &["docker"], None, ask), ProbeOutcome::Ok);
        assert_eq!(asked.get(), 2);
    }

    #[test]
    fn container_runtime_row_prefers_docker() {
        let row = container_runtime_row(
            Some(PathBuf::from("/usr/local/bin/docker")),
            Some(PathBuf::from("/usr/local/bin/podman")),
            ProbeOutcome::Ok,
            None,
        );
        assert_eq!(row.status, CheckStatus::Pass);
        assert!(row.detail.contains("docker"));
    }

    #[test]
    fn container_runtime_row_passes_with_podman_when_docker_missing() {
        let row = container_runtime_row(
            None,
            Some(PathBuf::from("/usr/local/bin/podman")),
            ProbeOutcome::Ok,
            None,
        );
        assert_eq!(row.status, CheckStatus::Pass);
        assert!(row.detail.contains("podman"));
    }

    /// A client binary with a stopped daemon used to pass, which meant a clean
    /// `doctor` followed by a failing spel guest build.
    #[test]
    fn container_runtime_row_warns_when_daemon_is_down() {
        let row = container_runtime_row(
            Some(PathBuf::from("/usr/bin/docker")),
            None,
            ProbeOutcome::Failed,
            None,
        );
        assert_eq!(row.status, CheckStatus::Warn);
        assert!(row.detail.contains("daemon is not responding"), "{row:?}");
        assert!(row.remediation.is_some(), "{row:?}");
    }

    #[test]
    fn container_runtime_row_warns_when_missing() {
        let row = container_runtime_row(None, None, ProbeOutcome::Ok, None);
        assert_eq!(row.status, CheckStatus::Warn);
        assert!(row.detail.contains("neither docker nor podman"));
        assert!(row.remediation.is_some());
    }

    /// Write `contents` to `root/rel`, creating parent directories.
    fn write_marker_file(root: &std::path::Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        fs::write(&path, contents).expect("write marker file");
    }

    /// The flat LEZ layout (v0.1.x): `sequencer/service/Cargo.toml`.
    #[test]
    fn standalone_support_found_in_flat_layout() {
        let tmp = tempdir().expect("tempdir");
        write_marker_file(
            tmp.path(),
            "sequencer/service/Cargo.toml",
            "[features]\nstandalone = []\n",
        );
        let row = check_standalone_support(tmp.path());
        assert_eq!(row.status, CheckStatus::Pass, "{row:?}");
    }

    /// The nested LEZ layout (v0.2.0+): the crate tree lives under `lez/`.
    /// This is the probe #234 missed and scaffold#240 added — without it a
    /// v0.2.0 checkout fails a check it should pass.
    #[test]
    fn standalone_support_found_in_nested_layout() {
        let tmp = tempdir().expect("tempdir");
        write_marker_file(
            tmp.path(),
            "lez/sequencer/service/Cargo.toml",
            "[features]\nstandalone = []\n",
        );
        let row = check_standalone_support(tmp.path());
        assert_eq!(row.status, CheckStatus::Pass, "{row:?}");
    }

    /// A checkout with the probed files present but no marker still fails —
    /// otherwise the two cases above would pass for the wrong reason.
    #[test]
    fn standalone_support_fails_when_no_layout_carries_the_marker() {
        let tmp = tempdir().expect("tempdir");
        write_marker_file(tmp.path(), "Cargo.toml", "[workspace]\n");
        write_marker_file(tmp.path(), "sequencer/service/Cargo.toml", "[package]\n");
        write_marker_file(
            tmp.path(),
            "lez/sequencer/service/Cargo.toml",
            "[package]\n",
        );
        write_marker_file(tmp.path(), "README.md", "# lez\n");
        let row = check_standalone_support(tmp.path());
        assert_eq!(row.status, CheckStatus::Fail, "{row:?}");
        assert!(row.remediation.is_some(), "{row:?}");
    }
}
