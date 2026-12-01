use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};

use crate::config::{default_basecamp_repo, default_lgpm_repo};
use crate::constants::{
    BASECAMP_ATTR, BASECAMP_AUTODISCOVER_SKIP_SUBDIRS, BASECAMP_BASE_DIR_LOGS,
    BASECAMP_BASE_DIR_MODULES, BASECAMP_BASE_DIR_MODULE_DATA, BASECAMP_BASE_DIR_PLUGINS,
    BASECAMP_BIN, BASECAMP_DEPENDENCIES, BASECAMP_MODULE_ROOT_ENV_VAR_USER_DIR,
    BASECAMP_PORTABLE_ATTRS, BASECAMP_PREINSTALLED_MODULES, BASECAMP_PROFILES_REL,
    BASECAMP_PROFILE_ALICE, BASECAMP_PROFILE_BOB, BASECAMP_SOURCE, BASECAMP_XDG_APP_SUBPATH_DEV,
    BASECAMP_XDG_APP_SUBPATH_PORTABLE, DEFAULT_BASECAMP_PIN, DEFAULT_BASECAMP_RELEASE,
    DEFAULT_LGPM_PIN, DEFAULT_MODULE_BUILDER_RELEASE, LGPM_ATTR, LGPM_ATTR_PORTABLE, LGPM_SOURCE,
    RETIRED_BASECAMP_PIN_SETS, RETIRED_DEPENDENCY_FLAKES, RETIRED_PREINSTALLED_MODULES,
};
use crate::model::{
    BasecampConfig, BasecampSource, BasecampState, ModuleEntry, ModuleRole, Project, RepoBuild,
    RepoRef,
};
use crate::process::{
    derive_log_path, print_output_enabled, run_capture, run_logged, set_print_output,
};
use crate::project::{load_project, resolve_cache_root, save_project_config};
use crate::repo::{sync_repo_to_pin_at_path_with_opts, RepoSyncOptions};
use crate::state::{read_basecamp_state, write_basecamp_state};
use crate::DynResult;

const BASECAMP_STATE_REL: &str = ".scaffold/state/basecamp.state";

#[derive(Debug, Clone)]
pub(crate) enum BasecampAction {
    Setup,
    Modules {
        paths: Vec<PathBuf>,
        flakes: Vec<String>,
        show: bool,
    },
    /// Pure replay: build and install everything captured in `state` (deps
    /// first). No source-set flags — use `basecamp modules` to change what's
    /// captured. If state is empty, transparently invokes `modules` in
    /// auto-discover mode and proceeds.
    Install {
        print_output: bool,
    },
    Launch {
        profile: String,
        /// `--log-file` selector: `None` = flag absent (fall back to config);
        /// `Some(None)` = bare flag (default path); `Some(Some(p))` = explicit.
        log_file: Option<Option<PathBuf>>,
    },
    /// Enter a module's Nix dev shell. Resolves the module's flake from
    /// `[modules.<name>]`, strips its output fragment, and execs
    /// `nix develop <flake>[#<dev_shell>]` from the project root.
    Develop {
        module: String,
        dev_shell: Option<String>,
    },
    /// Build project-module `.lgx` artefacts for one or more flake variants
    /// (`lgx`, `lgx-portable`) and symlink them into `.scaffold/basecamp/<dir>`
    /// in load order. Idempotent, no install side-effect. `role = Dependency`
    /// modules are ignored — the target host provides those. `module` narrows
    /// the build to a single project module. `build-portable` is the
    /// back-compat alias for `variants = ["lgx-portable"]`.
    Build {
        variants: Vec<String>,
        module: Option<String>,
    },
    /// Run a captured module via `nix run`. `host` accepts `standalone` (the
    /// module's own app — the only host today, and the default when `None`).
    /// Running a module as a configured Basecamp peer is follow-up work.
    Run {
        module: String,
        host: Option<String>,
    },
    /// Basecamp-specific doctor: captured modules summary, manifest variant
    /// check per seeded profile, and uncaptured-module drift against
    /// auto-discovery.
    Doctor {
        json: bool,
    },
    /// Print the resolved per-profile path manifest (xdg dirs, runtime dir,
    /// module/plugin dirs, log file). Read-only; no nix.
    Paths {
        profile: String,
        json: bool,
    },
    /// Print the canonical compatibility doc (`docs/basecamp-module-requirements.md`,
    /// embedded at compile time). Runnable outside a scaffold project so LLMs
    /// exploring the CLI can retrieve the rules before setup.
    Docs,
}

pub(crate) fn cmd_basecamp(action: BasecampAction) -> DynResult<()> {
    // `docs` is project-context-free: it prints a bundled doc so an LLM (or
    // human) can retrieve compatibility rules even before running `init`.
    if matches!(action, BasecampAction::Docs) {
        return cmd_basecamp_docs();
    }

    let project = load_project()?;
    basecamp_for_project(project, action)
}

/// Dispatch a basecamp action against an explicit project. Used by the CLI
/// (after cwd discovery) and the public API (with a caller-provided root).
pub(crate) fn basecamp_for_project(project: Project, action: BasecampAction) -> DynResult<()> {
    if matches!(action, BasecampAction::Docs) {
        return cmd_basecamp_docs();
    }

    match action {
        BasecampAction::Setup => cmd_basecamp_setup(project),
        BasecampAction::Modules {
            paths,
            flakes,
            show,
        } => cmd_basecamp_modules(project, paths, flakes, show, &NixLgxProbe),
        BasecampAction::Install { print_output } => {
            if print_output {
                set_print_output(true);
            }
            cmd_basecamp_install(project, &NixLgxProbe)
        }
        BasecampAction::Launch { profile, log_file } => {
            cmd_basecamp_launch(project, profile, log_file)
        }
        BasecampAction::Develop { module, dev_shell } => {
            cmd_basecamp_develop(project, module, dev_shell)
        }
        BasecampAction::Build { variants, module } => cmd_basecamp_build(project, variants, module),
        BasecampAction::Run { module, host } => cmd_basecamp_run(project, module, host),
        BasecampAction::Doctor { json } => cmd_basecamp_doctor(project, json),
        BasecampAction::Paths { profile, json } => cmd_basecamp_paths(project, profile, json),
        // Handled above via early return (project-context-free).
        BasecampAction::Docs => unreachable!("handled before load_project"),
    }
}

/// Canonical compatibility doc bundled at compile time. Single source of
/// truth: the markdown file at `docs/basecamp-module-requirements.md`.
const BASECAMP_MODULE_REQUIREMENTS_DOC: &str =
    include_str!("../../docs/basecamp-module-requirements.md");

/// Text used everywhere we want to point an LLM at the full compatibility
/// rules — error hints, help breadcrumbs, doctor output. Keep it short and
/// consistent so agents can pattern-match.
pub(crate) const COMPAT_DOCS_BREADCRUMB: &str =
    "See `logos-scaffold basecamp docs` for project compatibility rules.";

fn cmd_basecamp_docs() -> DynResult<()> {
    print!("{BASECAMP_MODULE_REQUIREMENTS_DOC}");
    Ok(())
}

/// Bail before any nix invocation if `nix` isn't on PATH. Without this,
/// `run_logged` surfaces `os error 2` from the spawn failure with no
/// signal that the missing executable is `nix` — a documented UX
/// regression (dogfooding scenario BCSETUP-006).
fn ensure_nix_present() -> DynResult<()> {
    if crate::process::which("nix").is_none() {
        bail!(
            "this command requires Nix (with flakes enabled) on PATH. \
             Install Nix from https://nixos.org/download.html, then re-run."
        );
    }
    Ok(())
}

fn cmd_basecamp_setup(mut project: Project) -> DynResult<()> {
    ensure_nix_present()?;

    // Pull or default-fill [repos.basecamp]. If the project has never been
    // through `lgs new` post-0.2.0 and lacks the section, fill it with the
    // canonical default and persist back.
    let mut basecamp_repo = project
        .config
        .basecamp_repo
        .clone()
        .unwrap_or_else(|| default_basecamp_repo(DEFAULT_BASECAMP_PIN));
    if basecamp_repo.source.is_empty() {
        basecamp_repo.source = BASECAMP_SOURCE.to_string();
    }
    if basecamp_repo.pin.is_empty() {
        basecamp_repo.pin = DEFAULT_BASECAMP_PIN.to_string();
    }
    // Always give the scalar `attr` a default when it's unset, even when a
    // per-platform `attr` map is configured: `effective_attr` falls back to
    // the scalar on a host the map doesn't cover, so without this the build
    // below would run `nix build .#` with an empty attr on unmapped systems.
    // The scalar is a fallback only — serialization still prefers the map, so
    // the user's `[repos.basecamp.attr]` map is not clobbered.
    if basecamp_repo.attr.is_empty() {
        basecamp_repo.attr = BASECAMP_ATTR.to_string();
    }

    // Same defaults for lgpm.
    let mut lgpm_repo = project
        .config
        .lgpm_repo
        .clone()
        .unwrap_or_else(|| default_lgpm_repo(DEFAULT_LGPM_PIN));
    if lgpm_repo.source.is_empty() {
        lgpm_repo.source = LGPM_SOURCE.to_string();
    }
    if lgpm_repo.pin.is_empty() {
        lgpm_repo.pin = DEFAULT_LGPM_PIN.to_string();
    }
    if lgpm_repo.attr.is_empty() {
        lgpm_repo.attr = if is_portable_basecamp(Some(&basecamp_repo)) {
            LGPM_ATTR_PORTABLE
        } else {
            LGPM_ATTR
        }
        .to_string();
    }

    // Persist the rewrite before anything slow can fail, then report it: the
    // `old -> new` lines must describe `scaffold.toml` as it is, not as it
    // would be had the builds below succeeded. If a build then fails, the
    // project sits on the new pins with the old binaries, which is exactly
    // what the stale-setup guard in `install` / `launch` / `doctor` reports.
    for line in persist_retired_pin_upgrade(&mut project, &mut basecamp_repo, &mut lgpm_repo)? {
        println!("{line}");
    }

    let (cache_root, _) = resolve_cache_root(&project)?;
    // Keyed by source as well as pin, like LEZ and spel: a fork pinned at the
    // same ref must not re-clone over another project's checkout.
    let basecamp_repo_path = crate::project::managed_repo_dir(
        &cache_root,
        "basecamp",
        &basecamp_repo.source,
        &basecamp_repo.pin,
    );

    println!("cloning basecamp at {}", basecamp_repo.pin);
    sync_repo_to_pin_at_path_with_opts(
        &basecamp_repo_path,
        &basecamp_repo.source,
        &basecamp_repo.pin,
        "basecamp",
        RepoSyncOptions::auto_reclone_cache_repo(),
    )?;

    // Same key for the build outputs, so a fork's `result` links stay apart.
    let pin_artifacts = cache_root.join("basecamp").join(
        basecamp_repo_path
            .file_name()
            .expect("managed_repo_dir ends in a pin component"),
    );
    fs::create_dir_all(&pin_artifacts)
        .with_context(|| format!("create {}", pin_artifacts.display()))?;

    let basecamp_bin = build_basecamp_app(
        &project.root,
        &basecamp_repo_path,
        basecamp_repo.effective_attr(nix_current_system()),
        &pin_artifacts,
        is_commit_sha(&basecamp_repo.pin),
    )?;
    // lgpm is built from a flake ref derived from [repos.lgpm].
    let lgpm_flake_ref = format_flake_ref(&lgpm_repo);
    let lgpm_bin = build_lgpm(&project.root, &pin_artifacts, &lgpm_flake_ref)?;

    let profiles_root = project.root.join(BASECAMP_PROFILES_REL);
    let seeded = seed_profiles(
        &profiles_root,
        &[BASECAMP_PROFILE_ALICE, BASECAMP_PROFILE_BOB],
        Some(&basecamp_repo),
    )?;
    println!("seeded profiles: {}", seeded.join(", "));

    let state_path = project.root.join(BASECAMP_STATE_REL);
    let state = BasecampState {
        pin: basecamp_repo.pin.clone(),
        lgpm_pin: lgpm_repo.pin.clone(),
        basecamp_bin: basecamp_bin.display().to_string(),
        lgpm_bin: lgpm_bin.display().to_string(),
    };
    write_basecamp_state(&state_path, &state)?;

    project.config.basecamp_repo = Some(basecamp_repo);
    project.config.lgpm_repo = Some(lgpm_repo);
    save_project_config(&project)?;

    println!("setup complete");
    Ok(())
}

/// Build a flake ref string from a `[repos.<name>]` entry where `build ==
/// NixFlake`. Format: `<source>/<pin>#<attr>` (matches the flake-ref format
/// the legacy `[basecamp].lgpm_flake` string used).
fn format_flake_ref(repo: &RepoRef) -> String {
    debug_assert!(repo.build == RepoBuild::NixFlake);
    let attr = repo.effective_attr(nix_current_system());
    if attr.is_empty() {
        format!("{}/{}", repo.source, repo.pin)
    } else {
        format!("{}/{}#{}", repo.source, repo.pin, attr)
    }
}

fn is_portable_basecamp(basecamp_repo: Option<&RepoRef>) -> bool {
    basecamp_repo
        .map(|r| BASECAMP_PORTABLE_ATTRS.contains(&r.effective_attr(nix_current_system())))
        .unwrap_or(false)
}

fn basecamp_xdg_subpath(basecamp_repo: Option<&RepoRef>) -> &'static str {
    if is_portable_basecamp(basecamp_repo) {
        BASECAMP_XDG_APP_SUBPATH_PORTABLE
    } else {
        BASECAMP_XDG_APP_SUBPATH_DEV
    }
}

/// Manifest `main` variant key basecamp resolves against when loading a
/// plugin on the current host. Returns `None` for unknown nix systems.
pub(crate) fn platform_variant_key(basecamp_repo: Option<&RepoRef>) -> Option<&'static str> {
    let portable = is_portable_basecamp(basecamp_repo);
    match (nix_current_system(), portable) {
        ("x86_64-linux", false) => Some("linux-amd64-dev"),
        ("x86_64-linux", true) => Some("linux-amd64"),
        ("aarch64-linux", false) => Some("linux-arm64-dev"),
        ("aarch64-linux", true) => Some("linux-arm64"),
        ("aarch64-darwin", false) => Some("darwin-arm64-dev"),
        ("aarch64-darwin", true) => Some("darwin-arm64"),
        ("x86_64-darwin", false) => Some("darwin-amd64-dev"),
        ("x86_64-darwin", true) => Some("darwin-amd64"),
        _ => None,
    }
}

/// The state recorded by `basecamp setup`. Errors when it is missing, its
/// binaries are gone, or they were built for other pins.
fn load_setup_state(project: &Project) -> DynResult<BasecampState> {
    let state = read_basecamp_state(&project.root.join(BASECAMP_STATE_REL)).unwrap_or_default();
    if state.basecamp_bin.is_empty()
        || state.lgpm_bin.is_empty()
        || !Path::new(&state.basecamp_bin).exists()
        || !Path::new(&state.lgpm_bin).exists()
    {
        bail!("basecamp not set up yet; run: logos-scaffold basecamp setup");
    }
    if let Some((_, stale)) = stale_setup(project, &state) {
        bail!("{stale}");
    }
    Ok(state)
}

/// `Some(message)` when the binaries `basecamp.state` records were built for
/// a different basecamp or `lgpm` pin than `scaffold.toml` now names — after a
/// pin edit, or after a scaffold upgrade whose `setup` has not run yet.
/// Installing with that `lgpm` or launching that app would silently run the
/// old release under scaffold's assumptions about the new one.
///
/// Returns `(component, message)`; `component` is `"basecamp"` or `"lgpm"`,
/// so doctor can name its row after the binary that is actually stale.
fn stale_setup(project: &Project, state: &BasecampState) -> Option<(&'static str, String)> {
    // `setup` always writes both repos; without one (or with a blank pin, or
    // a state file from before that pin was recorded) there is nothing to be
    // stale against.
    let stale = |label: &'static str, built: &str, repo: Option<&RepoRef>| {
        let configured = repo.map(|r| r.pin.as_str()).filter(|p| !p.is_empty())?;
        (!built.is_empty() && built != configured).then(|| {
            let message = format!(
                "{label} was set up for pin {built} but scaffold.toml now pins {configured}; \
                 run: logos-scaffold basecamp setup"
            );
            (label, message)
        })
    };
    stale(
        "basecamp",
        &state.pin,
        project.config.basecamp_repo.as_ref(),
    )
    .or_else(|| stale("lgpm", &state.lgpm_pin, project.config.lgpm_repo.as_ref()))
}

/// Where a project stands relative to scaffold's retired default pins (see
/// [`RETIRED_BASECAMP_PIN_SETS`]). Decided in one place so `setup` (which acts
/// on it) and `doctor` (which reports it) cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetiredPins {
    /// Neither pin is a retired default.
    None,
    /// The pair is a retired default set (or one half is, and the other is
    /// already current); `setup` moves both to the current defaults. Carries
    /// the retired release label.
    Upgradable(&'static str),
    /// Basecamp is a retired default but `[repos.lgpm]` was pinned elsewhere
    /// on purpose. Moving only basecamp would split the pair, so `setup`
    /// leaves both alone and `doctor` says so.
    Stuck(&'static str),
}

fn retired_pin_status(basecamp_repo: &RepoRef, lgpm_repo: &RepoRef) -> RetiredPins {
    let retired_basecamp = (basecamp_repo.source == BASECAMP_SOURCE)
        .then(|| {
            RETIRED_BASECAMP_PIN_SETS
                .iter()
                .find(|(_, pin, _)| *pin == basecamp_repo.pin)
        })
        .flatten();
    let retired_lgpm = (lgpm_repo.source == LGPM_SOURCE)
        .then(|| {
            RETIRED_BASECAMP_PIN_SETS
                .iter()
                .find(|(_, _, pin)| *pin == lgpm_repo.pin)
        })
        .flatten();
    let lgpm_current = lgpm_repo.pin.is_empty() || lgpm_repo.pin == DEFAULT_LGPM_PIN;
    let basecamp_current =
        basecamp_repo.pin.is_empty() || basecamp_repo.pin == DEFAULT_BASECAMP_PIN;
    match (retired_basecamp, retired_lgpm) {
        (Some((label, _, _)), Some(_)) => RetiredPins::Upgradable(label),
        (Some((label, _, _)), None) if lgpm_current => RetiredPins::Upgradable(label),
        (Some((label, _, _)), None) => RetiredPins::Stuck(label),
        (None, Some((label, _, _))) if basecamp_current => RetiredPins::Upgradable(label),
        _ => RetiredPins::None,
    }
}

/// Move a project off scaffold's retired default pins and return one line per
/// change for `setup` to print. The basecamp/`lgpm` pair only ever moves
/// together (see [`retired_pin_status`]), and a captured default companion
/// flake from [`RETIRED_DEPENDENCY_FLAKES`] is rewritten only when basecamp
/// ends up on the current default — the companion pins are built for it.
/// Any value that is not exactly a retired default is left as it is.
fn upgrade_retired_pins(
    basecamp_repo: &mut RepoRef,
    lgpm_repo: &mut RepoRef,
    modules: &mut std::collections::BTreeMap<String, ModuleEntry>,
) -> Vec<String> {
    let mut moved = Vec::new();
    if let RetiredPins::Upgradable(label) = retired_pin_status(basecamp_repo, lgpm_repo) {
        for (section, repo, current) in [
            ("repos.basecamp", &mut *basecamp_repo, DEFAULT_BASECAMP_PIN),
            ("repos.lgpm", &mut *lgpm_repo, DEFAULT_LGPM_PIN),
        ] {
            if repo.pin != current {
                moved.push(format!(
                    "[{section}].pin: {} (basecamp {label} default, retired) -> {current} \
                     (basecamp {DEFAULT_BASECAMP_RELEASE})",
                    repo.pin
                ));
                repo.pin = current.to_string();
            }
        }
    }
    if basecamp_repo.pin != DEFAULT_BASECAMP_PIN {
        return moved;
    }
    for (name, entry) in modules.iter_mut() {
        if entry.role != ModuleRole::Dependency {
            continue;
        }
        let retired = RETIRED_DEPENDENCY_FLAKES
            .iter()
            .any(|(n, flake)| n == name && *flake == entry.flake);
        let current = BASECAMP_DEPENDENCIES.iter().find(|(n, _)| n == name);
        if let (true, Some((_, current))) = (retired, current) {
            moved.push(format!(
                "[modules.{name}].flake: {} (retired default) -> {current}",
                entry.flake
            ));
            entry.flake = (*current).to_string();
        }
    }
    moved
}

/// Whether `bin` is the kind of entry point `.#<attr>` produces, so a reused
/// build result can never hand the dev stack a portable bundle (or the
/// reverse) — the XDG subpath and variant scaffold derive from `attr` would
/// then describe a different app than the one launched.
fn entry_point_matches_attr(bin: &Path, attr: &str) -> bool {
    let is_appimage = bin.extension().is_some_and(|e| e == "AppImage");
    let is_macos_bundle = bin.to_string_lossy().contains(".app/Contents/MacOS/");
    match attr {
        "bin-appimage" => is_appimage,
        "bin-macos-app" => is_macos_bundle,
        _ => !is_appimage && !is_macos_bundle,
    }
}

/// Run [`upgrade_retired_pins`] and, if anything moved, write `scaffold.toml`
/// *before* returning the lines that announce it. `setup` builds afterwards,
/// and a build can fail (the basecamp flake's evaluation alone needs ~5 GB of
/// RAM): announcing `old -> new` and then dying unsaved would leave the user
/// believing a rewrite happened that did not.
fn persist_retired_pin_upgrade(
    project: &mut Project,
    basecamp_repo: &mut RepoRef,
    lgpm_repo: &mut RepoRef,
) -> DynResult<Vec<String>> {
    let moved = upgrade_retired_pins(basecamp_repo, lgpm_repo, &mut project.config.modules);
    if moved.is_empty() {
        return Ok(moved);
    }
    project.config.basecamp_repo = Some(basecamp_repo.clone());
    project.config.lgpm_repo = Some(lgpm_repo.clone());
    save_project_config(project)?;
    let mut lines = vec!["updated scaffold.toml off retired default pins:".to_string()];
    lines.extend(moved.into_iter().map(|line| format!("  {line}")));
    Ok(lines)
}

/// A full 40-hex git commit id. Only such a pin names immutable flake inputs;
/// a tag or branch pin can move under the same name.
fn is_commit_sha(pin: &str) -> bool {
    pin.len() == 40 && pin.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Build basecamp's `.#<attr>` into `<out_dir>/<attr>-result` and return the
/// entry point inside it.
///
/// `out_dir` is keyed by pin, so when `pin_is_immutable` and that link already
/// resolves to a basecamp entry point, the result cannot differ and the build
/// is skipped. That is not just speed: evaluating the basecamp flake alone
/// takes minutes and ~5 GB of RAM even when every output is already in the
/// store, so a re-run of `setup` that re-evaluates is neither idempotent in
/// cost nor always possible on a small machine.
fn build_basecamp_app(
    project_root: &Path,
    repo: &Path,
    attr: &str,
    out_dir: &Path,
    pin_is_immutable: bool,
) -> DynResult<PathBuf> {
    let link = out_dir.join(format!("{attr}-result"));
    if pin_is_immutable && link.exists() {
        if let Some(bin) = resolve_basecamp_binary(&link)
            .ok()
            .filter(|bin| entry_point_matches_attr(bin, attr))
        {
            let target = fs::read_link(&link).unwrap_or_else(|_| link.clone());
            println!(
                "basecamp (.#{attr}) already built at {}; skipping nix build",
                target.display()
            );
            return Ok(bin);
        }
    }
    let log = derive_log_path(project_root, "setup-basecamp");
    let mut cmd = Command::new("nix");
    cmd.current_dir(repo)
        .arg("build")
        .arg(format!(".#{attr}"))
        .arg("--out-link")
        .arg(&link);
    run_logged(&mut cmd, &format!("building basecamp (.#{attr})"), &log)?;
    resolve_basecamp_binary(&link)
}

fn build_lgpm(project_root: &Path, out_dir: &Path, flake_ref: &str) -> DynResult<PathBuf> {
    let link = out_dir.join("lgpm-result");
    let log = derive_log_path(project_root, "setup-lgpm");
    let mut cmd = Command::new("nix");
    cmd.arg("build").arg(flake_ref).arg("--out-link").arg(&link);
    run_logged(&mut cmd, &format!("building lgpm ({flake_ref})"), &log)?;
    Ok(link.join("bin/lgpm"))
}

fn resolve_basecamp_binary(app_link: &Path) -> DynResult<PathBuf> {
    // Entry points basecamp 0.4.0 ships, per `[repos.basecamp].attr`:
    //
    //   - `#app` (dev): `bin/LogosBasecamp` is a `/bin/sh` launcher that
    //     exports `QT_PLUGIN_PATH` / `QML2_IMPORT_PATH` / `LD_LIBRARY_PATH` and
    //     execs the hidden `bin/.LogosBasecamp`. Launching the hidden binary
    //     directly starts an app that cannot find its Qt platform plugin or QML
    //     imports, so the launcher is the only correct entry point.
    //   - `#bin-bundle-dir` (Linux portable): same name, a bundle launcher over
    //     `bin/.LogosBasecamp.elf`.
    //   - `#bin-macos-app`: `LogosBasecamp.app/Contents/MacOS/LogosBasecamp`.
    //   - `#bin-appimage`: a single `*.AppImage` at the output root, no `bin/`.
    for rel in [
        format!("bin/{BASECAMP_BIN}"),
        format!("{BASECAMP_BIN}.app/Contents/MacOS/{BASECAMP_BIN}"),
    ] {
        let candidate = app_link.join(rel);
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    if let Some(appimage) = find_appimage(app_link) {
        return Ok(appimage);
    }
    bail!(
        "could not locate basecamp binary inside nix build result {} \
         (expected bin/{BASECAMP_BIN}, {BASECAMP_BIN}.app or a *.AppImage)",
        app_link.display()
    )
}

/// The single `*.AppImage` file at the root of a `#bin-appimage` build result,
/// if there is one.
fn find_appimage(app_link: &Path) -> Option<PathBuf> {
    let mut found = fs::read_dir(app_link)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|ext| ext == "AppImage"));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// Reject a profile name that isn't exactly one normal path component, so it
/// can't escape the profiles root when joined: `..`, `.`, an empty name, an
/// absolute path, or anything containing a separator are all refused. Shared
/// by `launch` (which seeds/scrubs under the name) and `paths`.
fn validate_profile_name(profile: &str) -> DynResult<()> {
    let mut comps = Path::new(profile).components();
    let single_normal = matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    );
    if !single_normal {
        bail!(
            "invalid profile name `{profile}`: must be a single path component \
             (no `/`, `..`, `.`, or absolute paths)"
        );
    }
    // A control char (e.g. a newline) passes the `Component::Normal` check but
    // yields surprising filesystem paths (`launch.state` under a `\n` name) and
    // unsafe terminal output.
    if profile.chars().any(char::is_control) {
        bail!("invalid profile name `{profile}`: must not contain control characters");
    }
    Ok(())
}

// Concurrent `launch <same-profile>` is undefined: no lock; two racing
// invocations leave partial state.
fn cmd_basecamp_launch(
    project: Project,
    profile: String,
    log_file: Option<Option<PathBuf>>,
) -> DynResult<()> {
    let state = load_setup_state(&project)?;

    // Any profile name is accepted (custom profiles beyond the alice/bob pair
    // setup seeds); an unknown profile is seeded on first launch below. The
    // name must be a single normal path component so it can't escape the
    // profiles root via `..`, a separator, or an absolute path.
    validate_profile_name(&profile)?;

    let profiles_root = project.root.join(BASECAMP_PROFILES_REL);
    let profile_dir = profiles_root.join(&profile);

    // Resolve the optional log destination: `--log-file` wins over the
    // per-profile `[basecamp.profiles.<profile>].log_file`. A bare `--log-file`
    // defaults to `<profile_dir>/basecamp.log`; `None` means no logging (exec).
    let log_dest: Option<PathBuf> = match log_file {
        Some(Some(p)) => Some(project.root.join(p)),
        Some(None) => Some(profile_dir.join("basecamp.log")),
        None => project
            .config
            .basecamp
            .as_ref()
            .and_then(|bc| bc.profiles.get(&profile))
            .and_then(|p| p.log_file.as_deref())
            .map(|rel| project.root.join(rel)),
    };

    // Clean-slate launch replays `[modules]` into the freshly-scrubbed
    // profile. An empty capture set would make that replay a silent no-op, so
    // the profile would come up with zero modules. Fail fast with a hint.
    if total_captured_modules(&project) == 0 {
        bail!("no modules captured — run `logos-scaffold basecamp modules` before launching.");
    }

    // Same fail-fast reasoning as the bail above: prepare the runtime dir
    // before the scrub + reinstall, not after. A hostile or unusable one is
    // then reported in milliseconds instead of after a multi-minute nix
    // build, and without having already wiped the profile.
    let runtime_dir =
        resolve_profile_runtime_dir(&project.root, &profile, project.config.basecamp.as_ref());
    ensure_private_runtime_dir(&runtime_dir)?;

    // Read the per-profile env file now too: a malformed one used to surface
    // only after the profile had been scrubbed and reinstalled.
    let env_file_vars = match project
        .config
        .basecamp
        .as_ref()
        .and_then(|bc| bc.profiles.get(&profile))
        .and_then(|p| p.env_file.as_deref())
    {
        Some(rel) => load_env_file(&project.root, rel)?,
        None => BTreeMap::new(),
    };

    // And the log destination: `run_with_log_tee` only creates it at the very
    // end, so an unwritable `--log-file` / `log_file` would otherwise cost the
    // user their running instance plus a scrub and reinstall.
    if let Some(dest) = log_dest.as_deref() {
        ensure_log_destination_writable(dest)?;
    }

    // Stop the profile's running instance only once every fail-fast check
    // above has passed, so a launch that refuses to start leaves the
    // instance the user already had running alone.
    let launch_state_path = profile_dir.join("launch.state");
    let expected_comm = basecamp_comm_candidates(&state.basecamp_bin);
    if let Some(pid) = read_launch_pid(&launch_state_path) {
        // PID reuse means we can't be sure the recorded PID still maps to basecamp.
        // Only issue signals if the PID's current comm matches; `kill_process_tree`
        // re-verifies the comm before each signal to reduce the TOCTOU window.
        if pid_comm_matches(pid, &expected_comm) {
            kill_process_tree(pid, &expected_comm);
        }
        let _ = fs::remove_file(&launch_state_path);
    }

    // Pre-seed in case a prior crash between scrub and re-seed left the profile
    // without its xdg subdirs; scrub assumes both exist. seed_profiles is
    // idempotent and cheap.
    let basecamp_repo_for_seed = project.config.basecamp_repo.as_ref();
    seed_profiles(&profiles_root, &[profile.as_str()], basecamp_repo_for_seed)?;
    scrub_profile_data_and_cache(&project.root, &profile_dir)?;
    // Re-seed after scrub: scrub removed xdg-data + xdg-cache; put their
    // module/plugin subtrees back before lgpm writes into them.
    seed_profiles(&profiles_root, &[profile.as_str()], basecamp_repo_for_seed)?;
    let (cache_root, _) = resolve_cache_root(&project)?;
    install_sources_into_profiles(
        &project,
        &state,
        &cache_root,
        &profiles_root,
        std::slice::from_ref(&profile),
    )?;

    // Variant pre-flight: warn if any installed module is missing the
    // expected `manifest.json` `main` key for the current platform + stack.
    // Dev basecamp hangs on click; portable basecamp drops the module at
    // scan time. Either way basecamp can't load the plugin, so catch it
    // before launch. Non-blocking.
    let basecamp_repo = project.config.basecamp_repo.as_ref();
    if let Some(expected) = platform_variant_key(basecamp_repo) {
        let issues = check_manifest_variants(&profile_dir, &profile, expected, basecamp_repo);
        let module_count = count_installed_modules(&profile_dir, basecamp_repo);
        if issues.is_empty() {
            println!(
                "launch: profile {profile} has {module_count} module(s); all {expected} variants present ✓"
            );
        } else {
            let names: Vec<String> = issues.iter().map(|i| i.module_name.clone()).collect();
            println!(
                "launch: profile {profile} has {module_count} module(s); \
                 {} missing {expected} variant ({}); \
                 run `logos-scaffold doctor` for details — basecamp won't load these plugins.",
                issues.len(),
                names.join(", ")
            );
        }
    }

    let mut env = launch_env(&profile_dir, &profile, &runtime_dir);
    pin_wayland_display(&mut env, |k| std::env::var_os(k));
    // Layer scaffold.toml-declared launch env on top of the scaffold-owned
    // base (#163): [basecamp.env_append] path joins, then the per-profile
    // env_file, then [basecamp.env] globals, then
    // [basecamp.profiles.<profile>.env] (profile wins).
    if let Some(bc) = project.config.basecamp.as_ref() {
        apply_launch_env_overrides(&mut env, bc, &profile, &env_file_vars, |k| {
            std::env::var_os(k)
        });
    }
    // Point basecamp's data-tree override at this profile. Runs after the
    // scaffold.toml env layering so a user-supplied relative value is
    // absolutized too.
    set_module_root_env(&mut env, &project.root, &profile_dir, basecamp_repo);
    println!("launching basecamp for profile {profile}");
    let mut cmd = Command::new(&state.basecamp_bin);
    for (k, v) in &env {
        cmd.env(k, v);
    }
    // No module publishes a port-override env var yet, so concurrent
    // alice/bob on one host may collide on module-level ports.
    match log_dest {
        // No log file: exec and hand the terminal straight to basecamp. exec
        // preserves the PID, so launch.state stays valid once it succeeds; on
        // failure the PID we wrote belongs to this about-to-exit scaffold
        // process, so remove the file before a later launch can kill whatever
        // reuses the PID.
        None => {
            write_launch_pid(&launch_state_path, std::process::id())?;
            let err = cmd.exec();
            let _ = fs::remove_file(&launch_state_path);
            bail!("failed to exec basecamp at {}: {err}", state.basecamp_bin);
        }
        // Log requested: exec can't tee, so spawn and fan output to the
        // terminal + file, recording the child's PID.
        Some(dest) => run_with_log_tee(cmd, &state.basecamp_bin, &launch_state_path, &dest),
    }
}

/// Check that `log_path` can be opened for writing, creating its parent
/// directory if needed. Opens in append mode and leaves any existing content
/// alone: the instance about to be replaced may still be writing to it, and
/// `run_with_log_tee` truncates it once that instance is gone.
fn ensure_log_destination_writable(log_path: &Path) -> DynResult<()> {
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create log dir {}", parent.display()))?;
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .with_context(|| format!("open log file {}", log_path.display()))?;
    Ok(())
}

/// Spawn basecamp with stdout/stderr teed to both the terminal and `log_path`,
/// wait for it, and exit with its status. Used instead of `exec` when a log
/// file is requested — `exec` would replace this process, leaving nowhere to
/// copy output into a file. The spawned child's PID is what `launch.state`
/// records.
fn run_with_log_tee(
    mut cmd: Command,
    bin: &str,
    launch_state_path: &Path,
    log_path: &Path,
) -> DynResult<()> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};

    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create log dir {}", parent.display()))?;
    }
    let log = fs::File::create(log_path)
        .with_context(|| format!("create log file {}", log_path.display()))?;
    println!("teeing basecamp output to {}", log_path.display());

    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn basecamp at {bin}"))?;
    write_launch_pid(launch_state_path, child.id())?;

    let log = Arc::new(Mutex::new(log));
    // One thread per stream copies bytes to the inherited fd and the shared log.
    let tee = |mut src: Box<dyn Read + Send>,
               mut sink: Box<dyn Write + Send>,
               log: Arc<Mutex<fs::File>>| {
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = src.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let _ = sink.write_all(&buf[..n]);
                let _ = sink.flush();
                if let Ok(mut f) = log.lock() {
                    let _ = f.write_all(&buf[..n]);
                }
            }
        })
    };
    let mut handles = Vec::new();
    if let Some(out) = child.stdout.take() {
        handles.push(tee(
            Box::new(out),
            Box::new(std::io::stdout()),
            Arc::clone(&log),
        ));
    }
    if let Some(err) = child.stderr.take() {
        handles.push(tee(
            Box::new(err),
            Box::new(std::io::stderr()),
            Arc::clone(&log),
        ));
    }
    let status = child
        .wait()
        .with_context(|| format!("wait basecamp at {bin}"))?;
    for h in handles {
        let _ = h.join();
    }
    let _ = fs::remove_file(launch_state_path);
    std::process::exit(
        status
            .code()
            .unwrap_or(if status.success() { 0 } else { 1 }),
    );
}

/// Resolved per-profile path manifest emitted by `basecamp paths`.
#[derive(Debug, serde::Serialize)]
struct BasecampProfilePaths {
    profile: String,
    profile_dir: String,
    xdg_config_home: String,
    xdg_data_home: String,
    xdg_cache_home: String,
    /// `HOME` launch would export, for modules that ignore XDG.
    home: String,
    /// `TMPDIR` launch would export. Same value as `xdg_runtime_dir`.
    tmpdir: String,
    /// `XDG_RUNTIME_DIR` launch would export. Always resolves; see
    /// [`resolve_profile_runtime_dir`].
    xdg_runtime_dir: String,
    /// Basecamp's own data-tree root for this profile — the value `launch`
    /// exports as `LOGOS_USER_DIR`. Every directory below is a child of it.
    module_root: String,
    modules_dir: String,
    plugins_dir: String,
    /// Where basecamp persists per-module state. Inside the scrubbed
    /// tree, so a relaunch discards it — see `scrub_profile_data_and_cache`.
    module_data_dir: String,
    /// Where basecamp writes its own per-session logs (distinct from
    /// scaffold's `--log-file` tee below). Also scrubbed on relaunch.
    app_logs_dir: String,
    launch_state: String,
    /// Where logs go when logging is enabled (configured `log_file`, else the
    /// path a bare `--log-file` would use).
    log_file: String,
    /// Resolved per-profile `env_file`, if configured.
    env_file: Option<String>,
}

/// `basecamp paths <profile>` — print the resolved per-profile path manifest.
/// Pure path resolution: no nix, no filesystem mutation, so it works before
/// `setup` to preview where a profile's data will live.
fn cmd_basecamp_paths(project: Project, profile: String, json: bool) -> DynResult<()> {
    validate_profile_name(&profile)?;
    let basecamp_repo = project.config.basecamp_repo.as_ref();
    let bc = project.config.basecamp.as_ref();
    let profiles_root = project.root.join(BASECAMP_PROFILES_REL);
    let profile_dir = profiles_root.join(&profile);
    let (modules_dir, plugins_dir) =
        profile_modules_and_plugins(&profiles_root, &profile, basecamp_repo);
    let module_root = profile_module_root(&profile_dir, basecamp_repo);
    let runtime_dir = resolve_profile_runtime_dir(&project.root, &profile, bc);
    let tmpdir = runtime_dir.clone();
    let profile_cfg = bc.and_then(|c| c.profiles.get(&profile));
    let log_file = profile_cfg
        .and_then(|p| p.log_file.as_deref())
        .map(|rel| project.root.join(rel))
        .unwrap_or_else(|| profile_dir.join("basecamp.log"));
    let env_file = profile_cfg
        .and_then(|p| p.env_file.as_deref())
        .map(|rel| project.root.join(rel));

    let paths = BasecampProfilePaths {
        profile: profile.clone(),
        profile_dir: profile_dir.display().to_string(),
        xdg_config_home: profile_dir.join("xdg-config").display().to_string(),
        xdg_data_home: profile_dir.join("xdg-data").display().to_string(),
        xdg_cache_home: profile_dir.join("xdg-cache").display().to_string(),
        home: profile_dir.join(PROFILE_HOME_DIR).display().to_string(),
        tmpdir: tmpdir.display().to_string(),
        xdg_runtime_dir: runtime_dir.display().to_string(),
        module_root: module_root.display().to_string(),
        modules_dir: modules_dir.display().to_string(),
        plugins_dir: plugins_dir.display().to_string(),
        module_data_dir: module_root
            .join(BASECAMP_BASE_DIR_MODULE_DATA)
            .display()
            .to_string(),
        app_logs_dir: module_root
            .join(BASECAMP_BASE_DIR_LOGS)
            .display()
            .to_string(),
        launch_state: profile_dir.join("launch.state").display().to_string(),
        log_file: log_file.display().to_string(),
        env_file: env_file.as_ref().map(|p| p.display().to_string()),
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&paths)?);
    } else {
        println!("basecamp profile `{}` paths:", paths.profile);
        println!("  profile_dir:      {}", paths.profile_dir);
        println!("  xdg_config_home:  {}", paths.xdg_config_home);
        println!("  xdg_data_home:    {}", paths.xdg_data_home);
        println!("  xdg_cache_home:   {}", paths.xdg_cache_home);
        println!("  home:             {}", paths.home);
        println!("  tmpdir:           {}", paths.tmpdir);
        println!("  xdg_runtime_dir:  {}", paths.xdg_runtime_dir);
        println!("  module_root:      {}", paths.module_root);
        println!("  modules_dir:      {}", paths.modules_dir);
        println!("  plugins_dir:      {}", paths.plugins_dir);
        println!("  module_data_dir:  {}", paths.module_data_dir);
        println!("  app_logs_dir:     {}", paths.app_logs_dir);
        println!("  launch_state:     {}", paths.launch_state);
        println!("  log_file:         {}", paths.log_file);
        println!(
            "  env_file:         {}",
            paths.env_file.as_deref().unwrap_or("(unset)")
        );
    }
    Ok(())
}

/// Per-profile `HOME` under the profile dir; see [`launch_env`].
const PROFILE_HOME_DIR: &str = "home";

/// Env map exported to the basecamp child on launch. Scaffold-owned names only;
/// module port-override vars are not yet registered. `runtime_dir` becomes both
/// `TMPDIR` and `XDG_RUNTIME_DIR`.
fn launch_env(
    profile_dir: &Path,
    profile_name: &str,
    runtime_dir: &Path,
) -> BTreeMap<String, OsString> {
    let mut env = BTreeMap::new();
    env.insert(
        "XDG_CONFIG_HOME".into(),
        profile_dir.join("xdg-config").into_os_string(),
    );
    env.insert(
        "XDG_DATA_HOME".into(),
        profile_dir.join("xdg-data").into_os_string(),
    );
    env.insert(
        "XDG_CACHE_HOME".into(),
        profile_dir.join("xdg-cache").into_os_string(),
    );
    // Per-profile HOME. Not every module honours XDG: the storage module
    // keeps its config, data and node key in `$HOME/.logos_storage`, so with
    // the caller's HOME every profile — and the user's own basecamp — shared
    // one storage identity and wrote outside the project. Kept across
    // launches like `xdg-config`.
    env.insert(
        "HOME".into(),
        profile_dir.join(PROFILE_HOME_DIR).into_os_string(),
    );
    // Per-profile TMPDIR (#89): liblogos_core binds each `logos_host`'s
    // QLocalServer socket at a hardcoded `logos_token_<module>` name under
    // `QStandardPaths::TempLocation` (== TMPDIR, else /tmp). Without a
    // per-profile TMPDIR, concurrent `launch alice` / `launch bob` collide on
    // `/tmp/logos_token_<module>`; the second bind unlinks the first, and the
    // first profile's Qt RemoteObjects replica then derefs a dangling
    // QMetaObject on its next socket read → SIGSEGV. A distinct temp root per
    // profile removes the race without any upstream change.
    //
    // A short `runtime_dir` (e.g. `/tmp/lgs-<profile>`) additionally dodges the
    // macOS `sun_path == 104` Unix-socket path limit that the long in-profile
    // `xdg-tmp` path can exceed; it also sets `XDG_RUNTIME_DIR`.
    env.insert("TMPDIR".into(), runtime_dir.as_os_str().to_owned());
    env.insert("XDG_RUNTIME_DIR".into(), runtime_dir.as_os_str().to_owned());
    env.insert("LOGOS_PROFILE".into(), profile_name.into());
    env
}

/// libwayland resolves a bare `WAYLAND_DISPLAY` (`wayland-0`) against
/// `XDG_RUNTIME_DIR`, which [`launch_env`] replaces with the private runtime
/// dir. Pin it to the caller's runtime dir so basecamp still reaches the
/// compositor (#345).
fn pin_wayland_display(
    env: &mut BTreeMap<String, OsString>,
    inherited: impl Fn(&str) -> Option<OsString>,
) {
    let Some(display) = inherited("WAYLAND_DISPLAY").filter(|d| !d.is_empty()) else {
        return;
    };
    if Path::new(&display).is_absolute() {
        return;
    }
    let Some(runtime) = inherited("XDG_RUNTIME_DIR").map(PathBuf::from) else {
        return;
    };
    if !runtime.is_absolute() {
        return;
    }
    env.insert(
        "WAYLAND_DISPLAY".into(),
        runtime.join(display).into_os_string(),
    );
}

/// Ensure basecamp's data-tree override ([`BASECAMP_MODULE_ROOT_ENV_VAR_USER_DIR`])
/// holds an **absolute** path pointing at the profile's installed module/plugin
/// root. Written on every host and stack.
///
/// Basecamp does not always honor `XDG_DATA_HOME`: it loads its
/// modules/plugins from `LOGOS_USER_DIR`, falling back to a
/// `QStandardPaths::AppDataLocation` path (on macOS
/// `~/Library/Application Support/Logos/LogosBasecamp[Dev]/`) when that is
/// unset. So although `launch_env` isolates the profile via `XDG_DATA_HOME` and
/// scaffold installs the profile's modules under `<profile>/xdg-data/<subpath>`,
/// the app never sees them on macOS unless the override points there — every
/// profile silently collapses onto the shared fallback dir and none of the
/// project's modules appear. On hosts that do honor XDG the value written is
/// the same root `XDG_DATA_HOME` already implies, so writing it
/// unconditionally costs nothing and keeps one code path.
///
/// The value **must be absolute**: basecamp absolutizes its `--user-dir`
/// *flag* but consumes the `LOGOS_USER_DIR` *env var* verbatim, so a relative
/// value scatters the app's state under whatever cwd it was launched from.
///
/// This finalizer therefore:
///   * defaults the key to the profile's absolute module root
///     (`<profile>/xdg-data/<basecamp_xdg_subpath>`, e.g.
///     `.../Logos/LogosBasecamp` for the portable stack) when unset, and
///   * rewrites any caller-supplied relative value (from `[basecamp.env]` /
///     `[basecamp.profiles.<name>.env]`) to absolute against the project root,
///     so a relative value can't silently break the launch, and
///   * treats an empty (or whitespace-only) caller value as unset — absolutizing
///     `""` would collapse to the project root, which is not a module root.
///
/// The transform is platform-independent, so it stays unit-testable on any
/// host.
fn set_module_root_env(
    env: &mut BTreeMap<String, OsString>,
    project_root: &Path,
    profile_dir: &Path,
    basecamp_repo: Option<&RepoRef>,
) {
    let key = BASECAMP_MODULE_ROOT_ENV_VAR_USER_DIR;
    match env
        .get(key)
        .filter(|v| !v.to_string_lossy().trim().is_empty())
    {
        Some(existing) => {
            let path = PathBuf::from(existing);
            if path.is_relative() {
                env.insert(key.into(), absolutize(project_root, &path).into_os_string());
            }
        }
        None => {
            let default_dir = profile_dir
                .join("xdg-data")
                .join(basecamp_xdg_subpath(basecamp_repo));
            env.insert(
                key.into(),
                absolutize(project_root, &default_dir).into_os_string(),
            );
        }
    }
}

/// Resolve `path` to an absolute path. Absolute inputs pass through unchanged; a
/// relative input is joined onto `base` (the project root, itself absolute for
/// the normal `load_project` discovery path). A relative `base` (possible via
/// `load_project_at`, which accepts any root) is best-effort canonicalized
/// first so the result is absolute whenever `base` exists on disk.
fn absolutize(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if base.is_relative() {
        if let Ok(abs_base) = base.canonicalize() {
            return abs_base.join(path);
        }
    }
    base.join(path)
}

/// Resolve the per-profile runtime dir (`TMPDIR` / `XDG_RUNTIME_DIR` root).
/// Precedence: configured `[basecamp.profiles.<name>].runtime_dir`
/// (project-relative or absolute) > `/tmp/lgs-<project-hash>-<profile>`.
///
/// Always resolves — there is deliberately no `None` case. A profile without a
/// temp root of its own would fall back to a shared `/tmp`, which is the
/// cross-profile `logos_token_<module>` collision #89 guards against; a
/// fallback *inside* the profile dir reintroduces the socket-in-the-flake-tree
/// build failure this default exists to avoid. Returning `PathBuf` keeps both
/// out of reach by construction.
fn resolve_profile_runtime_dir(
    project_root: &Path,
    profile: &str,
    basecamp: Option<&BasecampConfig>,
) -> PathBuf {
    if let Some(rt) = basecamp
        .and_then(|bc| bc.profiles.get(profile))
        .and_then(|p| p.runtime_dir.as_deref())
    {
        return project_root.join(rt);
    }
    // Default: a short, project-scoped temp root OUTSIDE the project tree.
    //
    // It must live outside the project because a module project's flake is
    // usually the project root itself, and `nix build path:<root>#lgx` copies
    // that whole tree into the store. `launch` leaves a live `logos_token_*`
    // Unix socket in the profile's temp dir, and nix refuses to copy a socket
    // ("file ... has an unsupported type"), so an in-project temp root made
    // every `basecamp install` / `basecamp launch` after the first launch fail
    // — and made concurrent alice/bob launches (BCLAUNCH-002) fail against each
    // other's live sockets, which no amount of scrubbing can fix.
    //
    // The project-root hash keeps two checkouts from sharing a temp root, and
    // the whole path stays far below the macOS `sun_path == 104` budget that
    // the long in-profile path could exceed.
    PathBuf::from(format!(
        "/tmp/lgs-{}-{profile}",
        project_root_tag(project_root)
    ))
}

/// Create the per-profile runtime dir as a private (0700) directory we own.
///
/// The default runtime dir lives under `/tmp`, which is world-writable, and
/// its name is derived from the project path rather than a secret — so another
/// local user can pre-create it and wait. The sticky bit stops them removing a
/// dir we already own, but not claiming the name first. Whatever ends up there
/// holds the modules' `logos_token_*` sockets, so a hostile or merely
/// world-readable dir means another user can reach a running module.
///
/// Three cases:
/// - Missing: create it with 0700 already set, so there is no window in which
///   it exists with umask-derived permissions.
/// - Ours: tighten to 0700 if the mode is loose.
/// - Someone else's: `set_permissions` fails with `EPERM`, which is the
///   ownership check — no `libc::getuid` needed.
///
/// A symlink is rejected outright rather than followed, so a pre-planted link
/// cannot redirect the sockets somewhere else.
fn ensure_private_runtime_dir(dir: &Path) -> DynResult<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing to use runtime dir {} — it is a symlink. Remove it, or point \
                     `[basecamp.profiles.<profile>].runtime_dir` somewhere you control.",
                    dir.display()
                );
            }
            if !meta.is_dir() {
                bail!(
                    "refusing to use runtime dir {} — it exists but is not a directory.",
                    dir.display()
                );
            }
            if meta.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).with_context(|| {
                    format!(
                        "cannot restrict permissions on runtime dir {} — it is owned by another \
                         user. Remove it, or set `[basecamp.profiles.<profile>].runtime_dir`.",
                        dir.display()
                    )
                })?;
            }
        }
        Err(_) => {
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
            }
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("create runtime dir {}", dir.display()))?;
        }
    }

    // Re-check after the fact: a racing swap between the stat above and the
    // chmod would otherwise go unnoticed.
    let meta =
        fs::symlink_metadata(dir).with_context(|| format!("stat runtime dir {}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!(
            "runtime dir {} changed type while being prepared — refusing to launch.",
            dir.display()
        );
    }
    Ok(())
}

/// Short, stable tag for a project root — first 8 hex of the sha256 of its
/// canonical path. Used to scope shared-temp paths per project.
fn project_root_tag(project_root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let canon = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canon.as_os_str().as_encoded_bytes());
    crate::hex(&hasher.finalize()[..4])
}

/// The `[modules]` entry named `module`, or an error listing the known names.
fn captured_module<'a>(project: &'a Project, module: &str) -> DynResult<&'a ModuleEntry> {
    project.config.modules.get(module).ok_or_else(|| {
        let known: Vec<&str> = project.config.modules.keys().map(String::as_str).collect();
        let known = if known.is_empty() {
            "none captured yet".to_string()
        } else {
            known.join(", ")
        };
        anyhow!(
            "no module `{module}` in scaffold.toml [modules] (known: {known}). \
             Capture project sources with `logos-scaffold basecamp modules`."
        )
    })
}

/// `lgs basecamp develop <module>` — enter a module's Nix dev shell.
///
/// Resolves the module's flake from `[modules.<module>]`, strips its output
/// fragment (e.g. `#lgx`), and execs `nix develop <flake>[#<dev_shell>]` from
/// the project root so any in-shell `lgs` invocation resolves to this project.
/// The module lookup runs before the `nix` presence check, so an unknown
/// module name fails fast with the known-module list even on a host without
/// Nix.
fn cmd_basecamp_develop(
    project: Project,
    module: String,
    dev_shell: Option<String>,
) -> DynResult<()> {
    let entry = captured_module(&project, &module)?;

    ensure_nix_present()?;

    let target = nix_flake_target(&project.root, &entry.flake, dev_shell.as_deref());
    println!("entering dev shell for module `{module}` ({target})");

    let mut cmd = Command::new("nix");
    cmd.current_dir(&project.root)
        .arg("develop")
        .arg(&target)
        .args(sibling_override_args(&project, entry, &target))
        // The dev shell starts in the project root (current_dir above), so an
        // in-shell `lgs` already discovers this project via its normal
        // cwd-upward search. These vars are exported as extra context for
        // scripts/tooling in the shell — SCAFFOLD_PROJECT_ROOT (the project
        // root) and LOGOS_PROFILE (the module name for this dev session);
        // `load_project` itself does not read them.
        .env("SCAFFOLD_PROJECT_ROOT", &project.root)
        .env("LOGOS_PROFILE", &module);

    let err = cmd.exec();
    // exec() only returns on failure.
    bail!("failed to exec `nix develop {target}`: {err}");
}

/// `--override-input <name> path:<sibling>` arguments for running `entry`'s
/// flake directly (`nix run` / `nix develop`), the same rewrite `install` and
/// `build` apply: a `path:../<sibling>` input resolves inside the store copy
/// of the flake otherwise, and pure evaluation refuses it. Every captured
/// project module is a candidate sibling.
fn sibling_override_args(project: &Project, entry: &ModuleEntry, target: &str) -> Vec<String> {
    let src = module_entry_to_source(&project.root, entry);
    let siblings: Vec<BasecampSource> = project
        .config
        .modules
        .values()
        .filter(|e| e.role == ModuleRole::Project)
        .map(|e| module_entry_to_source(&project.root, e))
        .collect();
    resolve_sibling_overrides(&src, &siblings, target)
        .into_iter()
        .flat_map(|(name, value)| ["--override-input".to_string(), name, value])
        .collect()
}

/// Build a `nix develop`/`nix run` target from a module's stored flake ref.
/// Strips any output fragment after `#` (e.g. `#lgx`), absolutizes path-style
/// refs the same way `launch`/`install` do, then re-attaches the requested
/// attr (if any). `None` selects the flake's default output.
fn nix_flake_target(project_root: &Path, flake: &str, attr: Option<&str>) -> String {
    let bare = flake.split_once('#').map_or(flake, |(b, _)| b);
    let normalized = normalize_flake_ref(project_root, bare);
    match attr {
        Some(attr) => format!("{normalized}#{attr}"),
        None => normalized,
    }
}

/// `lgs basecamp run <module> [--host standalone]` — run a captured module via
/// `nix run`, mirroring `develop`'s exec model (resolve the flake from
/// `[modules.<module>]`, then exec from the project root).
///
/// `standalone` is the only host today (and the default): run the module's own
/// app — `nix run <flake>` (the flake's `apps.<system>.default`), or
/// `#<standalone_app>` when `[modules.<name>].standalone_app` is set. Running a
/// module as a configured Basecamp peer (build + install + launch a profile in
/// one shot) is tracked as separate follow-up work; until then, use
/// `basecamp install` then `basecamp launch <profile>`.
///
/// The module lookup runs before the `nix` presence check so an unknown module
/// name fails fast with the known-module list even on a host without Nix.
fn cmd_basecamp_run(project: Project, module: String, host: Option<String>) -> DynResult<()> {
    let entry = captured_module(&project, &module)?;

    // `nix run` needs a flake. A module captured via `--path <file.lgx>` is a
    // prebuilt artefact with no runnable app — reject it with a fix-it hint
    // rather than letting `nix run path:/…/file.lgx` fail opaquely.
    if let BasecampSource::Path(p) = module_entry_to_source(&project.root, entry) {
        bail!(
            "module `{module}` was captured as a prebuilt `.lgx` path (`{p}`), which \
             `basecamp run` cannot launch. Point `[modules.{module}]` at a flake \
             source instead: edit its entry in scaffold.toml, or remove it and \
             re-capture with `basecamp modules --flake <ref>#lgx` (re-running \
             `basecamp modules` keeps existing entries, so it won't replace a path \
             capture on its own)."
        );
    }

    ensure_nix_present()?;

    // `standalone` is the only host today; default to it when `--host` is
    // omitted. The `other` arm still catches a stray host string passed via
    // the public Rust API (e.g. a not-yet-wired `basecamp`).
    let host = host.unwrap_or_else(|| "standalone".to_string());
    match host.as_str() {
        "standalone" => {
            // `apps.<system>.default` by default (bare `nix run <flake>`); an
            // explicit `standalone_app` overrides the app attr.
            let target =
                nix_flake_target(&project.root, &entry.flake, entry.standalone_app.as_deref());
            println!("running module `{module}` (standalone host: {target})");
            let mut cmd = Command::new("nix");
            cmd.current_dir(&project.root)
                .arg("run")
                .arg(&target)
                .args(sibling_override_args(&project, entry, &target));
            // A UI module's `nix run` (logos-module-builder after 0.3.3) opens
            // it in basecamp's standalone mode via
            // `nix run ${LOGOS_BASECAMP:-github:logos-co/logos-basecamp}#dev`,
            // i.e. basecamp `master` unless told otherwise. Point it at the
            // project's pinned basecamp so `run` and `launch` exercise the
            // same release. A caller's own LOGOS_BASECAMP wins; flakes that
            // never read it are unaffected.
            if std::env::var_os(LOGOS_BASECAMP_ENV_VAR).is_none() {
                let basecamp = pinned_basecamp_flake(project.config.basecamp_repo.as_ref());
                println!("  {LOGOS_BASECAMP_ENV_VAR}={basecamp} (the project's pinned basecamp)");
                cmd.env(LOGOS_BASECAMP_ENV_VAR, basecamp);
            }
            let err = cmd.exec();
            // exec() only returns on failure.
            bail!("failed to exec `nix run {target}`: {err}");
        }
        other => bail!("unknown --host `{other}`; expected `standalone`"),
    }
}

/// Env var logos-module-builder's standalone launcher reads for the basecamp
/// flake whose `#dev` app it runs (`lib/mkBasecampApp.nix`).
const LOGOS_BASECAMP_ENV_VAR: &str = "LOGOS_BASECAMP";

/// The project's pinned basecamp as a flake ref without an output, for
/// [`LOGOS_BASECAMP_ENV_VAR`]. `[repos.basecamp].source` is a git URL (it is
/// what `setup` clones), so a URL source becomes `git+<url>?rev=<pin>` (or
/// `?ref=` for a branch or tag); anything else is taken to be a flake ref
/// already and gets `/<pin>`. Unset fields fall back to scaffold's defaults,
/// as in `setup`.
fn pinned_basecamp_flake(repo: Option<&RepoRef>) -> String {
    let source = repo
        .map(|r| r.source.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(BASECAMP_SOURCE);
    let pin = repo
        .map(|r| r.pin.as_str())
        .filter(|p| !p.is_empty())
        .unwrap_or(DEFAULT_BASECAMP_PIN);
    let is_url = ["https://", "http://", "ssh://", "file://"]
        .iter()
        .any(|scheme| source.starts_with(scheme));
    if is_url {
        let key = if is_commit_sha(pin) { "rev" } else { "ref" };
        format!("git+{source}?{key}={pin}")
    } else if source.starts_with("git+") {
        let key = if is_commit_sha(pin) { "rev" } else { "ref" };
        let sep = if source.contains('?') { '&' } else { '?' };
        format!("{source}{sep}{key}={pin}")
    } else {
        format!("{source}/{pin}")
    }
}

/// Layer scaffold.toml-declared launch env (#163) onto the scaffold-owned
/// `launch_env` base. Resolution order, last-writer-wins per key:
///   1. `[basecamp.env_append]` — `:`-join each list onto the value `lgs`
///      inherited (`inherited(key)`), so basecamp's own paths aren't clobbered.
///   2. `[basecamp.profiles.<profile>.env_file]` — already parsed into
///      `env_file_vars` by the caller; sourced before the `env` layers.
///   3. `[basecamp.env]` — global plain replace.
///   4. `[basecamp.profiles.<profile>.env]` — per-profile plain replace (wins).
///
/// `inherited` is injected (real caller passes `std::env::var_os`) so the
/// append semantics are unit-testable without touching the process environment.
fn apply_launch_env_overrides(
    env: &mut BTreeMap<String, OsString>,
    cfg: &BasecampConfig,
    profile: &str,
    env_file_vars: &BTreeMap<String, String>,
    inherited: impl Fn(&str) -> Option<OsString>,
) {
    for (key, paths) in &cfg.env_append {
        if paths.is_empty() {
            continue;
        }
        // Build the combined value in OsString space so a non-UTF8 base value
        // (valid on Unix, e.g. a path with odd bytes) isn't corrupted by a
        // lossy round-trip. Base is the value scaffold already set, else what
        // `lgs` inherited; only the `:` separator and the (UTF-8) configured
        // paths are appended.
        let mut combined = env
            .get(key)
            .cloned()
            .or_else(|| inherited(key))
            .unwrap_or_default();
        if !combined.is_empty() {
            combined.push(":");
        }
        combined.push(paths.join(":"));
        env.insert(key.clone(), combined);
    }
    for (key, val) in env_file_vars {
        env.insert(key.clone(), OsString::from(val));
    }
    for (key, val) in &cfg.env {
        env.insert(key.clone(), OsString::from(val));
    }
    if let Some(p) = cfg.profiles.get(profile) {
        for (key, val) in &p.env {
            env.insert(key.clone(), OsString::from(val));
        }
    }
}

/// Parse a per-profile `env_file` (dotenv-style `KEY=VALUE` lines) into a map,
/// resolved relative to the project root. Blank lines and `#` comments are
/// skipped, an optional leading `export ` is stripped, and matching single or
/// double quotes around the value are removed.
fn load_env_file(project_root: &Path, rel: &str) -> DynResult<BTreeMap<String, String>> {
    let path = project_root.join(rel);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("read basecamp profile env_file {}", path.display()))?;
    let mut out = BTreeMap::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            bail!(
                "{}:{}: expected KEY=VALUE, got {raw:?}",
                path.display(),
                i + 1
            );
        };
        let key = k.trim();
        if key.is_empty() {
            bail!("{}:{}: empty env var name", path.display(), i + 1);
        }
        // A control char in the name reaches `Command::env` and fails opaquely
        // at spawn; reject it here with a located, deterministic error. (`=`
        // can't occur — `split_once('=')` already consumed the first one.)
        if key.chars().any(char::is_control) {
            bail!(
                "{}:{}: env var name {key:?} must not contain control characters",
                path.display(),
                i + 1
            );
        }
        let val = v.trim();
        let val = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(val);
        out.insert(key.to_string(), val.to_string());
    }
    Ok(out)
}

/// Remove a profile's `xdg-data` and `xdg-cache` trees. Refuses to operate on any
/// path outside `<project>/.scaffold/basecamp/profiles/` — guards against a
/// caller that constructs an absolute profile_dir pointing elsewhere.
fn scrub_profile_data_and_cache(project_root: &Path, profile_dir: &Path) -> DynResult<()> {
    let safe_root = project_root.join(BASECAMP_PROFILES_REL);
    // canonicalize() requires every path component to exist. Create safe_root up
    // front so the canonical form is well-defined before the prefix check. For
    // profile_dir we canonicalize the parent (which must exist — we just made it)
    // and append the final component, matching how the path would resolve.
    fs::create_dir_all(&safe_root).with_context(|| format!("create {}", safe_root.display()))?;
    let canon_safe = safe_root
        .canonicalize()
        .with_context(|| format!("canonicalize {}", safe_root.display()))?;
    let canon_profile = canonicalize_under(profile_dir)?;
    if !canon_profile.starts_with(&canon_safe) {
        bail!(
            "refusing to scrub {} — outside the profiles root {}",
            canon_profile.display(),
            canon_safe.display()
        );
    }
    for xdg in ["xdg-data", "xdg-cache", "xdg-tmp"] {
        // `xdg-tmp` is the legacy in-profile temp root. Newly launched
        // profiles get a temp root outside the project (see
        // `resolve_profile_runtime_dir`), but a profile launched by an older
        // scaffold still has stale `logos_token_*` sockets here — and any
        // socket inside the project tree breaks `nix build path:<root>#...`.
        // Scrubbing it lets such a project heal itself on the next launch.
        let dir = profile_dir.join(xdg);
        if dir.exists() {
            fs::remove_dir_all(&dir).with_context(|| format!("scrub {}", dir.display()))?;
        }
    }
    Ok(())
}

/// Canonicalize `p`, allowing the final component not to exist yet (canonicalize
/// the parent and re-append). Returns an error if the parent is missing or a
/// symlink to somewhere that doesn't resolve — never silently falls back.
fn canonicalize_under(p: &Path) -> DynResult<PathBuf> {
    if let Ok(c) = p.canonicalize() {
        return Ok(c);
    }
    let parent = p
        .parent()
        .ok_or_else(|| anyhow::anyhow!("path has no parent: {}", p.display()))?;
    let file = p
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("path has no final component: {}", p.display()))?;
    let canon_parent = parent
        .canonicalize()
        .with_context(|| format!("canonicalize {}", parent.display()))?;
    Ok(canon_parent.join(file))
}

fn read_launch_pid(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("pid=") {
            if let Ok(pid) = rest.parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

/// Atomic PID write via tmp-file + rename. A crash mid-write would otherwise
/// leave a truncated `launch.state` that reads back as malformed garbage.
fn write_launch_pid(path: &Path, pid: u32) -> DynResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let tmp = path.with_extension("state.tmp");
    fs::write(&tmp, format!("pid={pid}\n")).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))
}

/// Process names the launched basecamp may report, each truncated to 15 bytes
/// to match `/proc/<pid>/comm` semantics on Linux so [`pid_comm_matches`] can
/// compare directly.
///
/// Several names, because what scaffold execs is not always what ends up
/// running. Basecamp's Linux entry points are shell launchers that set Qt env
/// and then `exec` a hidden sibling binary:
///
///   * dev (`.#app`): `bin/LogosBasecamp` execs `bin/.LogosBasecamp` — the
///     live process reports `.LogosBasecamp`.
///   * Linux portable (`.#bin-bundle-dir`): `bin/LogosBasecamp` execs
///     `bin/.LogosBasecamp.elf` — reported as `.LogosBasecamp.` (15 bytes).
///   * `#bin-appimage`: the AppImage runtime runs the bundled
///     `usr/bin/LogosBasecamp` launcher, so the process reports the portable
///     bundle's names, never the `*.AppImage` file name.
///   * macOS bundle: no launcher, the resolved path is the process.
///
/// Matching only the resolved basename therefore misses the launcher cases,
/// and the miss is silent: `launch` skips the kill and the previous instance
/// keeps the profile's sockets and ports while a second one starts. So the
/// candidate set is the basename plus every name a launcher of that basename
/// is known to `exec`, rather than loosening the comparison to a prefix match.
fn basecamp_comm_candidates(basecamp_bin: &str) -> Vec<String> {
    let base = Path::new(basecamp_bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("basecamp");
    let truncate = |s: &str| -> String { s.chars().take(15).collect() };
    let mut candidates = vec![truncate(base)];
    let mut add = |name: String| {
        if !name.is_empty() && !candidates.contains(&name) {
            candidates.push(name);
        }
    };
    // An AppImage never reports its own file name: its runtime starts
    // `AppRun`, which runs the bundled `usr/bin/LogosBasecamp` launcher over
    // `.LogosBasecamp.elf`.
    let base = if base.ends_with(".AppImage") {
        add(truncate(BASECAMP_BIN));
        BASECAMP_BIN
    } else {
        base
    };
    // A dotted resolved name (we execed the hidden binary directly) needs the
    // undotted twin instead; anything else needs the hidden twins added.
    match base.strip_prefix('.') {
        Some(undotted) => add(truncate(undotted.trim_end_matches(".elf"))),
        None => {
            add(truncate(&format!(".{base}")));
            add(truncate(&format!(".{base}.elf")));
        }
    }
    candidates
}

/// True if the running process at `pid` has a comm matching any of `expected`.
/// Uses portable `ps -p` so this works on Linux and macOS. Returns false if `ps`
/// fails (process gone, PID reused by a process we can't inspect, etc.) — fail
/// closed: the caller skips the kill on a mismatch.
///
/// Both sides are truncated to 15 bytes (the kernel `/proc/<pid>/comm` limit)
/// before comparison, so a 20-byte binary name like `logos-basecamp-dev` still
/// matches a `comm` of `logos-basecamp-`. Equality is strict after truncation —
/// a prefix like `logos-bas` does not match `logos-basecamp-`.
fn pid_comm_matches(pid: u32, expected: &[String]) -> bool {
    let out = Command::new("ps")
        .arg("-p")
        .arg(pid.to_string())
        .arg("-o")
        .arg("comm=")
        .output();
    let Ok(out) = out else { return false };
    if !out.status.success() {
        return false;
    }
    let comm = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if comm.is_empty() {
        return false;
    }
    // ps may print a leading path (BSD) or just the comm (Linux). Compare
    // basenames and tolerate the 15-byte comm truncation either side.
    let comm_base = Path::new(&comm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&comm);
    let comm_trunc: String = comm_base.chars().take(15).collect();
    if comm_trunc.is_empty() {
        return false;
    }
    expected
        .iter()
        .any(|candidate| candidate.chars().take(15).collect::<String>() == comm_trunc)
}

/// Kill the process tree rooted at `pid`. Enumerates descendants via `/proc`
/// (Linux) and falls back to `pkill -P` on other Unix hosts where `/proc` isn't
/// available. Every signal is gated on a fresh `pid_comm_matches(pid, expected)`
/// check so a PID that was recycled between our entry check and the actual kill
/// doesn't get signalled at all. Descendants are always KILLed after the grace
/// period — the parent may exit before its children, leaving them orphaned to
/// init while still bound to profile ports.
fn kill_process_tree(pid: u32, expected_comm: &[String]) {
    // Snapshot descendants *before* TERM — once the parent starts exiting, its
    // children get reparented to init and we lose the ppid linkage.
    let descendants = collect_descendant_pids(pid);
    for child in &descendants {
        send_signal(*child, "-TERM");
    }
    if pid_comm_matches(pid, expected_comm) {
        send_signal(pid, "-TERM");
    }
    let parent_exited = wait_for_exit(pid, Duration::from_millis(1500));
    for child in &descendants {
        send_signal(*child, "-KILL");
    }
    if !parent_exited && pid_comm_matches(pid, expected_comm) {
        send_signal(pid, "-KILL");
        let _ = wait_for_exit(pid, Duration::from_millis(500));
    }
}

/// Best-effort `kill <signal> <pid>`. Most descendants have already exited by
/// the time the `-KILL` sweep reaches them, so `kill`'s "No such process" is
/// the expected outcome, not an error worth printing.
fn send_signal(pid: u32, signal: &str) {
    let _ = Command::new("kill")
        .arg(signal)
        .arg(pid.to_string())
        .stderr(std::process::Stdio::null())
        .status();
}

/// BFS over `/proc/<pid>/stat` to collect every descendant PID rooted at
/// `root`. On non-Linux hosts (no `/proc`), falls back to a one-level `pgrep -P`
/// — best-effort; grandchildren may be missed on macOS until v2 tracks them via
/// process groups.
fn collect_descendant_pids(root: u32) -> Vec<u32> {
    if Path::new("/proc").is_dir() {
        return linux_descendant_pids(root);
    }
    // Non-Linux fallback: direct children only.
    let out = Command::new("pgrep")
        .arg("-P")
        .arg(root.to_string())
        .output();
    let Ok(out) = out else { return Vec::new() };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect()
}

fn linux_descendant_pids(root: u32) -> Vec<u32> {
    // Build child-map: ppid -> [pid...].
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // /proc/<pid>/stat layout: `<pid> (<comm>) <state> <ppid> ...`
        // `comm` can contain spaces/parens; split on the *last* ')'.
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let rest = stat[rparen + 1..].trim_start();
        let mut fields = rest.split_ascii_whitespace();
        let _state = fields.next();
        let Some(ppid_str) = fields.next() else {
            continue;
        };
        let Ok(ppid) = ppid_str.parse::<u32>() else {
            continue;
        };
        children.entry(ppid).or_default().push(pid);
    }

    let mut out = Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();
    let mut queue: VecDeque<u32> = VecDeque::new();
    queue.push_back(root);
    while let Some(p) = queue.pop_front() {
        if let Some(kids) = children.get(&p) {
            for &k in kids {
                if seen.insert(k) {
                    out.push(k);
                    queue.push_back(k);
                }
            }
        }
    }
    out
}

/// `pid_alive`, not `pid_running`: wait until the pid is reaped, not merely
/// exited (a zombie still answers `kill -0`).
fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !crate::process::pid_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Validate, reject-empty, and de-duplicate the requested build variants. The
/// CLI constrains these to a `ValueEnum`, but the public Rust API takes a
/// free-form `Vec<String>`, so an unexpected value (empty list, unknown attr,
/// or one with path separators — each becomes a `.scaffold/basecamp/<dir>`
/// component wiped via `remove_dir_all`) must be rejected here. Duplicates are
/// dropped (first-seen order preserved) so the same output dir isn't wiped and
/// rebuilt twice.
fn normalize_build_variants(variants: Vec<String>) -> DynResult<Vec<String>> {
    if variants.is_empty() {
        bail!("no build variant requested; expected at least one of `lgx`, `lgx-portable`");
    }
    for variant in &variants {
        if variant != "lgx" && variant != "lgx-portable" {
            bail!("unknown build variant `{variant}`; expected `lgx` or `lgx-portable`");
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = variants;
    out.retain(|v| seen.insert(v.clone()));
    Ok(out)
}

/// `lgs basecamp build [--variant lgx|lgx-portable|all] [--module NAME]` —
/// build the project's `.lgx` artefacts and symlink them into
/// `.scaffold/basecamp/<variant-dir>/` in load order, without installing them
/// into any profile (idempotent: no writes to `basecamp.state` or profiles).
///
/// Operates on `role = Project` modules only — `role = Dependency` companions
/// are skipped (the target basecamp/AppImage provides its own). Each variant
/// is a flake output attr: `lgx` (dev) builds the captured `#lgx` refs as-is;
/// `lgx-portable` attr-swaps `#lgx` → `#lgx-portable` first. `module` restricts
/// the build to a single captured project module.
///
/// `build-portable` is the back-compat alias for `build --variant lgx-portable`.
fn cmd_basecamp_build(
    project: Project,
    variants: Vec<String>,
    module: Option<String>,
) -> DynResult<()> {
    // Reject empty/unknown input and drop duplicates before anything touches
    // the filesystem (see `normalize_build_variants`).
    let variants = normalize_build_variants(variants)?;

    let mut project_modules: std::collections::BTreeMap<String, ModuleEntry> = project
        .config
        .modules
        .iter()
        .filter(|(_, e)| e.role == ModuleRole::Project)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    // `--module` narrows what gets *built*, not what counts as a local
    // sibling: a selected module's `path:../<sibling>` inputs still have to be
    // overridden to the sibling's working tree, or nix resolves them inside
    // the store copy and fails under pure evaluation.
    let sibling_modules = project_modules.clone();
    if let Some(name) = &module {
        if !project_modules.contains_key(name) {
            let known: Vec<&str> = project_modules.keys().map(String::as_str).collect();
            let known = if known.is_empty() {
                "none captured".to_string()
            } else {
                known.join(", ")
            };
            bail!(
                "no project module `{name}` in scaffold.toml [modules] \
                 (project modules: {known})"
            );
        }
        project_modules.retain(|k, _| k == name);
    }

    if project_modules.is_empty() {
        bail!(
            "no project modules captured in scaffold.toml; run `basecamp modules` \
             first (auto-discover), or capture explicitly with \
             `basecamp modules --flake <ref>#lgx` or `basecamp modules --path \
             <file.lgx>`. `build` operates on captured project sources only — it \
             never discovers."
        );
    }

    // Nix preflight comes after the modules-empty guard so a user without
    // nix who has nothing captured still gets the more specific
    // "run basecamp modules" hint first.
    ensure_nix_present()?;

    // Order project modules so each appears AFTER its own project-internal
    // deps (leaves first). Basecamp loads `.lgx` artefacts in the order the
    // user hands them to it — emitting bottom-up means a module's deps are
    // already resolved by the time basecamp tries to resolve its symbols.
    let ordered_names = topo_order_project_modules(&project.root, &project_modules);

    for variant in &variants {
        build_modules_for_variant(
            &project,
            &project_modules,
            &sibling_modules,
            &ordered_names,
            variant,
        )?;
    }
    Ok(())
}

/// Build every (topo-ordered) project module for a single flake `variant` and
/// symlink the outputs into `.scaffold/basecamp/<variant-dir>/` with
/// load-ordered, human-readable `<NN>-<module>.lgx` names. The directory is
/// wiped and recreated so a re-run never leaves stale symlinks from modules
/// that have since been removed.
fn build_modules_for_variant(
    project: &Project,
    project_modules: &std::collections::BTreeMap<String, ModuleEntry>,
    sibling_modules: &std::collections::BTreeMap<String, ModuleEntry>,
    ordered_names: &[String],
    variant: &str,
) -> DynResult<()> {
    // Rewrite each project source for this variant: attr-swap `#lgx` →
    // `#<variant>` on flake refs; pass Path sources through unchanged (they're
    // pre-built). The swap is a no-op when variant == "lgx".
    let for_variant = |entry: &ModuleEntry| match module_entry_to_source(&project.root, entry) {
        BasecampSource::Path(p) => BasecampSource::Path(p),
        BasecampSource::Flake(f) => BasecampSource::Flake(swap_flake_attr(&f, "lgx", variant)),
    };
    let sources: Vec<BasecampSource> = ordered_names
        .iter()
        .map(|name| for_variant(&project_modules[name]))
        .collect();
    // Every captured project module is a candidate sibling, including ones
    // `--module` left out of `sources`.
    let siblings: Vec<BasecampSource> = sibling_modules.values().map(for_variant).collect();

    // Local symlink dir: basecamp's AppImage "install lgx" button opens a
    // file picker starting in the project, and /nix/store/…-source paths
    // are painful to navigate by hand.
    let out_dir = project
        .root
        .join(".scaffold/basecamp")
        .join(variant_output_subdir(variant));
    let _ = fs::remove_dir_all(&out_dir);
    fs::create_dir_all(&out_dir).with_context(|| format!("create {}", out_dir.display()))?;

    let mut outputs: Vec<PathBuf> = Vec::new();
    for (index, (name, src)) in ordered_names.iter().zip(sources.iter()).enumerate() {
        let store_paths: Vec<PathBuf> = match src {
            BasecampSource::Path(p) => vec![build_portable_resolve_path(Path::new(p))?],
            BasecampSource::Flake(flake_ref) => {
                // Sibling overrides computed against the post-swap set so
                // path-sibling inputs resolve locally like they do at install.
                let overrides = resolve_sibling_overrides(src, &siblings, flake_ref);
                let inv = build_portable_nix_invocation(flake_ref, &overrides, variant);
                run_build_portable_nix(&project.root, flake_ref, &inv, variant)?
            }
        };

        // Symlink each store path into `out_dir` with a load-ordered,
        // human-readable name. Two-digit index so a file-browser sorts the
        // list the same way the user should load them in basecamp.
        let load_order = format!("{:02}", index + 1);
        let multiple = store_paths.len() > 1;
        for store_path in &store_paths {
            let link_name = if multiple {
                let stem = store_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("out");
                format!("{load_order}-{name}-{stem}.lgx")
            } else {
                format!("{load_order}-{name}.lgx")
            };
            let link_path = out_dir.join(&link_name);
            std::os::unix::fs::symlink(store_path, &link_path).with_context(|| {
                format!(
                    "symlink {} -> {}",
                    link_path.display(),
                    store_path.display()
                )
            })?;
            outputs.push(link_path);
        }
    }

    println!(
        "{variant} .lgx artefacts (in load order, symlinked into {}):",
        out_dir.display()
    );
    for out in &outputs {
        println!("  {}", out.display());
    }
    Ok(())
}

/// Subdir under `.scaffold/basecamp/` for a build variant. `lgx-portable`
/// keeps the historical `portable` name (the docs and the AppImage hand-load
/// workflow reference it); other variants use their bare attr name.
fn variant_output_subdir(variant: &str) -> &str {
    match variant {
        "lgx-portable" => "portable",
        other => other,
    }
}

/// Order `project_modules` so each module appears AFTER every
/// project-internal module it declares as a `metadata.json` dependency.
/// Modules with no project-internal deps come first, in alphabetical
/// order. Non-project deps (anything not keyed in `project_modules`) are
/// ignored — they're resolved at runtime, not load-time here.
///
/// Falls back to the remaining alphabetical order if a cycle is detected
/// (extremely unlikely in practice; a cycle would also mean the modules
/// can't load in any order and basecamp will error anyway — we just don't
/// want `build-portable` to hang).
fn topo_order_project_modules(
    project_root: &Path,
    project_modules: &std::collections::BTreeMap<String, ModuleEntry>,
) -> Vec<String> {
    let mut remaining: std::collections::BTreeMap<String, Vec<String>> = project_modules
        .iter()
        .map(|(name, entry)| {
            let src = module_entry_to_source(project_root, entry);
            let declared = read_source_metadata_dependencies(&src);
            let project_internal_deps: Vec<String> = declared
                .into_iter()
                .map(|d| d.name)
                .filter(|d| d != name && project_modules.contains_key(d))
                .collect();
            (name.clone(), project_internal_deps)
        })
        .collect();

    let mut out: Vec<String> = Vec::with_capacity(remaining.len());
    while !remaining.is_empty() {
        let mut ready: Vec<String> = remaining
            .iter()
            .filter(|(_, deps)| deps.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        ready.sort();

        if ready.is_empty() {
            // Cycle or unreachable state. Emit the rest alphabetically so
            // output stays deterministic; operator will see the load error
            // at basecamp runtime.
            let mut rest: Vec<String> = remaining.keys().cloned().collect();
            rest.sort();
            out.extend(rest);
            break;
        }

        for name in &ready {
            remaining.remove(name);
            out.push(name.clone());
        }
        for deps in remaining.values_mut() {
            deps.retain(|d| !ready.contains(d));
        }
    }
    out
}

/// Swap the attribute suffix on a flake ref: `path:/abs#lgx` → `path:/abs#lgx-portable`.
/// If the ref's attr differs from `expected`, the ref is returned unchanged
/// (trust the user; they explicitly pinned a non-default attr via
/// `basecamp modules --flake <ref>#<other>`).
fn swap_flake_attr(flake_ref: &str, expected: &str, replacement: &str) -> String {
    match flake_ref.rsplit_once('#') {
        Some((base, attr)) if attr == expected => format!("{base}#{replacement}"),
        Some((_, _)) => flake_ref.to_string(),
        None => flake_ref.to_string(),
    }
}

/// Attr-swap captured `#lgx` flake refs to `#lgx-portable` when basecamp is
/// portable, the same way `build-portable` does. Dev basecamp is a no-op.
/// Path sources and already-pinned non-default attrs pass through.
fn apply_module_attr_for_stack(
    sources: Vec<BasecampSource>,
    basecamp_repo: Option<&RepoRef>,
) -> Vec<BasecampSource> {
    if !is_portable_basecamp(basecamp_repo) {
        return sources;
    }
    sources
        .into_iter()
        .map(|src| match src {
            BasecampSource::Flake(r) => {
                BasecampSource::Flake(swap_flake_attr(&r, "lgx", "lgx-portable"))
            }
            other => other,
        })
        .collect()
}

/// Command-line arguments (after `nix`) plus an optional working-directory
/// override. For `path:<abs>#<attr>` refs we cd into `<abs>` and invoke
/// `nix build .#<attr>` so the default `./result-<attr>` symlink lands next
/// to the flake. For remote refs we stay in the caller's cwd.
#[derive(Debug, PartialEq, Eq)]
struct NixBuildInvocation {
    cwd_override: Option<PathBuf>,
    args: Vec<String>,
}

fn build_portable_nix_invocation(
    flake_ref: &str,
    overrides: &[(String, String)],
    default_attr: &str,
) -> NixBuildInvocation {
    let (cwd_override, ref_arg) = match flake_path_prefix(flake_ref) {
        Some(abs) => {
            let attr = flake_ref
                .split_once('#')
                .map(|(_, a)| a)
                .unwrap_or(default_attr);
            (Some(PathBuf::from(abs)), format!(".#{attr}"))
        }
        // Remote ref (github:, git+, …). Pin the requested variant attr when
        // the captured ref omits a `#<attr>` fragment — otherwise nix would
        // build the flake's default package, ignoring `--variant`.
        None if flake_ref.contains('#') => (None, flake_ref.to_string()),
        None => (None, format!("{flake_ref}#{default_attr}")),
    };

    let mut args = vec!["build".to_string(), ref_arg];
    for (name, value) in overrides {
        args.push("--override-input".to_string());
        args.push(name.clone());
        args.push(value.clone());
    }
    args.push("--print-out-paths".to_string());

    NixBuildInvocation { cwd_override, args }
}

/// Validate a `--path` source and return its canonical absolute path.
fn build_portable_resolve_path(src: &Path) -> DynResult<PathBuf> {
    if !src.is_file() || !src.extension().is_some_and(|e| e == "lgx") {
        bail!("path `{}` is not a .lgx file", src.display());
    }
    Ok(src.canonicalize().unwrap_or_else(|_| src.to_path_buf()))
}

fn run_build_portable_nix(
    project_root: &Path,
    flake_ref: &str,
    inv: &NixBuildInvocation,
    variant: &str,
) -> DynResult<Vec<PathBuf>> {
    println!("building {flake_ref}");
    let mut cmd = Command::new("nix");
    match &inv.cwd_override {
        Some(cwd) => {
            cmd.current_dir(cwd);
        }
        None => {
            cmd.current_dir(project_root);
        }
    }
    for a in &inv.args {
        cmd.arg(a);
    }
    let output = cmd
        .output()
        .with_context(|| format!("spawn nix build {flake_ref}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if (stderr.contains("does not provide attribute") || stderr.contains("missing attribute"))
            && stderr.contains(variant)
        {
            bail!(
                "flake `{flake_ref}` does not expose `{variant}`. Add a \
                 `packages.<system>.{variant}` output to your module's flake.nix, \
                 or build a different `--variant`.\n{COMPAT_DOCS_BREADCRUMB}"
            );
        }
        bail!(
            "nix build {flake_ref} failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }
    // `nix build --print-out-paths` today emits only store paths on stdout;
    // diagnostics go to stderr. Accept only lines that look like absolute
    // filesystem paths so a future nix version that adds trailing summary
    // text to stdout doesn't pollute our output list. Users with non-standard
    // store prefixes (rare) still work — we don't hard-require `/nix/store/`.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let store_paths: Vec<PathBuf> = stdout
        .lines()
        .map(|s| s.trim())
        .filter(|s| s.starts_with('/'))
        .map(PathBuf::from)
        .collect();
    if store_paths.is_empty() {
        bail!("nix build {flake_ref} returned no output paths");
    }
    let mut results = Vec::new();
    for sp in store_paths {
        if sp.is_dir() {
            results.extend(list_lgx(&sp)?);
        } else {
            results.push(sp);
        }
    }
    Ok(results)
}

/// Extract the rev / tag segment from a `github:owner/repo/<ref>#…` flake
/// ref. Returns `None` for non-github refs or refs without a ref segment.
/// Used by the doctor dep-pin drift row.
fn github_flake_ref_rev(flake_ref: &str) -> Option<&str> {
    let rest = flake_ref.strip_prefix("github:")?;
    let before_frag = rest.split_once('#').map_or(rest, |(b, _)| b);
    let parts: Vec<&str> = before_frag.split('/').collect();
    if parts.len() < 3 {
        return None;
    }
    Some(parts[2])
}

/// Given a source flake's local path and a dep name declared in its
/// `metadata.json`, try to find that name as an input in the sibling
/// `flake.lock` and return a `github:<owner>/<repo>/<rev>#lgx` ref.
///
/// Returns `None` if no local `flake.lock`, no matching input, or the
/// locked input isn't a github ref we can reconstruct. Non-fatal: callers
/// fall back to the next precedence layer.
fn resolve_dep_from_project_flake_lock(source_flake_path: &Path, dep_name: &str) -> Option<String> {
    let lock_path = source_flake_path.join("flake.lock");
    let text = fs::read_to_string(&lock_path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let root = json.pointer("/nodes/root/inputs")?.as_object()?;
    // The root `inputs` object is a mapping of declared-input-name → node-id.
    // The node-id is typically the same as the input name but may be
    // suffixed with `_N` when multiple inputs share a name. Match on the
    // declared input name, not the node key.
    let node_id = root.get(dep_name)?.as_str()?;
    let locked = json.pointer(&format!("/nodes/{node_id}/locked"))?;
    let ty = locked.get("type")?.as_str()?;
    if ty != "github" {
        return None;
    }
    let owner = locked.get("owner")?.as_str()?;
    let repo = locked.get("repo")?.as_str()?;
    let rev = locked.get("rev")?.as_str()?;
    Some(format!("github:{owner}/{repo}/{rev}#lgx"))
}

/// Capture the project module set into `[modules.*]` in
/// scaffold.toml. Sole writer of that section. `install` / `build-portable`
/// / `launch` only read it — they never discover on their own.
///
/// Three modes:
/// - `--show`: read-only; print the table grouped by role.
/// - Explicit (non-empty `paths` or `flakes`): captured set = exactly those
///   args as `role = "project"` entries.
/// - Auto (default, no args): walk project flakes; record as `role =
///   "project"`.
///
/// Each source's `metadata.json.dependencies` are then resolved and captured
/// as `role = "dependency"` entries.
///
/// Idempotency: if a module_name already exists in `[modules]`, its
/// entry is preserved — user intent (a hand-edited flake or role override)
/// wins over re-derivation.
fn cmd_basecamp_modules(
    mut project: Project,
    paths: Vec<PathBuf>,
    flakes: Vec<String>,
    show: bool,
    probe: &dyn LgxFlakeProbe,
) -> DynResult<()> {
    let existing_modules: std::collections::BTreeMap<String, ModuleEntry> =
        project.config.modules.clone();

    if show {
        print_modules_table("captured modules", &existing_modules);
        return Ok(());
    }
    // Production probes shell out to nix, so keep the missing-nix UX local to
    // the modules implementation. Unit-test probes opt out below.
    if probe.requires_nix() {
        ensure_nix_present()?;
    }

    let explicit = !paths.is_empty() || !flakes.is_empty();
    let flakes: Vec<String> = flakes
        .into_iter()
        .map(|f| normalize_flake_ref(&project.root, &f))
        .collect();

    let project_sources: Vec<BasecampSource> = if explicit {
        let mut out = Vec::new();
        for p in &paths {
            out.push(BasecampSource::Path(p.display().to_string()));
        }
        for f in &flakes {
            out.push(BasecampSource::Flake(f.clone()));
        }
        out
    } else {
        discover_project_sources(&project, probe)?
    };

    // Derive module_name per source, emit one stderr note per heuristic
    // guess, and insert into the table. Existing keys are left untouched.
    let mut new_modules = existing_modules.clone();
    for src in &project_sources {
        let (name, note) = derive_module_name(src)?;
        if let Some(n) = note {
            eprintln!("{}", assumption_note_line(&n));
        }
        new_modules.entry(name).or_insert_with(|| ModuleEntry {
            flake: relativize_flake_ref(&project.root, &flake_ref(src)),
            role: ModuleRole::Project,
            standalone_app: None,
        });
    }

    // Resolve manifest-declared runtime dependencies against the captured
    // set + scaffold defaults. Fails fast if any declared dep is unresolvable.
    let dep_entries = resolve_manifest_dependencies(&project_sources, &new_modules)?;
    for (name, entry) in dep_entries {
        new_modules.insert(name, entry);
    }

    // "previous modules (for reference)" block so reverting is copy-paste.
    print_modules_table("previous modules (for reference)", &existing_modules);

    project.config.modules = new_modules;
    save_project_config(&project)?;

    print_modules_table("captured modules", &project.config.modules);

    Ok(())
}

fn print_modules_table(header: &str, modules: &std::collections::BTreeMap<String, ModuleEntry>) {
    println!("{header}:");
    if modules.is_empty() {
        println!("  (none)");
        return;
    }
    let mut project_entries: Vec<_> = modules
        .iter()
        .filter(|(_, e)| e.role == ModuleRole::Project)
        .collect();
    let mut dep_entries: Vec<_> = modules
        .iter()
        .filter(|(_, e)| e.role == ModuleRole::Dependency)
        .collect();
    project_entries.sort_by_key(|(k, _)| k.as_str());
    dep_entries.sort_by_key(|(k, _)| k.as_str());

    println!("  project_sources:");
    if project_entries.is_empty() {
        println!("    (none)");
    } else {
        for (name, entry) in project_entries {
            println!("    {name} = {}", entry.flake);
        }
    }
    println!("  dependencies:");
    if dep_entries.is_empty() {
        println!("    (none)");
    } else {
        for (name, entry) in dep_entries {
            println!("    {name} = {}", entry.flake);
        }
    }
}

/// Captured at `basecamp modules` time when scaffold infers a `module_name`
/// for a source whose `metadata.json` wasn't readable locally (github flake,
/// `.lgx` file without a sibling manifest). Printed once to stderr via
/// `assumption_note_line`, then the inferred name is written to scaffold.toml
/// where the user can correct it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssumptionNote {
    pub(crate) flake_ref: String,
    pub(crate) inferred_name: String,
}

/// Derive a `module_name` for a captured source. Returns `(name, Option<note>)`:
/// - `Some(note)` when the name had to be guessed (github repo slug, or
///   `.lgx` filename stem when no sibling `metadata.json` exists).
/// - `None` when the name was read directly from a `metadata.json.name` on
///   the local filesystem.
///
/// `path:` flakes without a readable `metadata.json` return an error, not a
/// fallback — the source directory is on disk and the file is part of the
/// module contract; a missing file is user-fixable, not guessable.
pub(crate) fn derive_module_name(
    src: &BasecampSource,
) -> DynResult<(String, Option<AssumptionNote>)> {
    match src {
        BasecampSource::Flake(flake_ref) => {
            if let Some(local) = flake_path_prefix(flake_ref) {
                let metadata_path = Path::new(local).join("metadata.json");
                let text = fs::read_to_string(&metadata_path).with_context(|| {
                    format!(
                        "read metadata.json for {flake_ref}: {} missing or unreadable",
                        metadata_path.display()
                    )
                })?;
                let json: serde_json::Value = serde_json::from_str(&text)
                    .with_context(|| format!("parse {}", metadata_path.display()))?;
                let raw = json.get("name").and_then(|v| v.as_str()).ok_or_else(|| {
                    anyhow::anyhow!(
                        "{} missing `name` field required for module identity",
                        metadata_path.display()
                    )
                })?;
                let name = normalize_and_validate_module_name(raw, &metadata_path.display())?;
                return Ok((name, None));
            }
            // Non-path flake (github:, git+, …) — guess from the ref itself.
            let raw = guess_name_from_github_ref(flake_ref).unwrap_or_else(|| {
                // Last-ditch: use whatever is after the final '/' before '#'
                let before_frag = flake_ref
                    .split_once('#')
                    .map_or(flake_ref.as_str(), |(b, _)| b);
                before_frag
                    .rsplit('/')
                    .next()
                    .unwrap_or(before_frag)
                    .replace('-', "_")
            });
            let inferred = normalize_and_validate_module_name(&raw, flake_ref)?;
            Ok((
                inferred.clone(),
                Some(AssumptionNote {
                    flake_ref: flake_ref.clone(),
                    inferred_name: inferred,
                }),
            ))
        }
        BasecampSource::Path(p) => {
            let pb = PathBuf::from(p);
            let sibling_metadata = pb.parent().map(|d| d.join("metadata.json"));
            if let Some(metadata_path) = &sibling_metadata {
                if let Ok(text) = fs::read_to_string(metadata_path) {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some(raw) = json.get("name").and_then(|v| v.as_str()) {
                            let name =
                                normalize_and_validate_module_name(raw, &metadata_path.display())?;
                            return Ok((name, None));
                        }
                    }
                }
            }
            let raw = pb.file_stem().and_then(|s| s.to_str()).unwrap_or("unknown");
            let stem = normalize_and_validate_module_name(raw, p)?;
            Ok((
                stem.clone(),
                Some(AssumptionNote {
                    flake_ref: p.clone(),
                    inferred_name: stem,
                }),
            ))
        }
    }
}

/// Lowercase `raw` and confirm it matches the TOML bare-key charset scaffold
/// uses for `[modules.<name>]` section headers — `[a-z0-9_-]` with a
/// non-dash first character. Guards against section-header injection through
/// `metadata.json`'s `name` or a github-slug derivation when that name flows
/// into the serialized scaffold.toml.
fn normalize_and_validate_module_name(
    raw: &str,
    source: &dyn std::fmt::Display,
) -> DynResult<String> {
    let normalized = raw.to_lowercase();
    let first_ok = normalized
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let rest_ok = normalized
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !first_ok || !rest_ok {
        bail!(
            "invalid module name `{raw}` from {source}: must match [a-z0-9_-] with a \
             non-dash first character (case is normalized). Edit the source's metadata.json \
             `name` field, or hand-edit `[modules]` in scaffold.toml."
        );
    }
    Ok(normalized)
}

/// Format the user-facing note printed once per heuristic guess. Names the
/// flake ref and the inferred `module_name`, and points at `scaffold.toml`
/// as the place to correct it.
pub(crate) fn assumption_note_line(note: &AssumptionNote) -> String {
    format!(
        "note: flake `{}` — assumed module_name = `{}`. If wrong, edit `[modules]` in scaffold.toml.",
        note.flake_ref, note.inferred_name,
    )
}

/// Best-guess `module_name` from a `github:<owner>/<repo>[/<ref>][#<attr>]`
/// flake ref: repo slug, strip `logos-` prefix, replace `-` with `_`. Returns
/// `None` for non-github refs.
fn guess_name_from_github_ref(flake_ref: &str) -> Option<String> {
    let rest = flake_ref.strip_prefix("github:")?;
    let before_frag = rest.split_once('#').map_or(rest, |(b, _)| b);
    let repo = before_frag.split('/').nth(1)?;
    // Case-insensitive prefix strip so `Logos-Foo` and `logos-foo` normalize
    // the same way. `normalize_and_validate_module_name` lowercases after.
    let stripped = if repo.len() >= 6 && repo[..6].eq_ignore_ascii_case("logos-") {
        &repo[6..]
    } else {
        repo
    };
    Some(stripped.replace('-', "_"))
}

/// Read `metadata.json` from a flake source's local filesystem path and
/// collect its `dependencies: [...]` array. Returns empty for remote flakes
/// (no local path to read) or path-sources (`.lgx` files are build artefacts,
/// not source directories).
fn read_source_metadata_dependencies(src: &BasecampSource) -> Vec<DeclaredDependency> {
    let BasecampSource::Flake(flake_ref) = src else {
        return Vec::new();
    };
    let Some(local_path) = flake_path_prefix(flake_ref) else {
        return Vec::new(); // github:, git+, http(s):, etc. — no local walk
    };
    let metadata_path = Path::new(local_path).join("metadata.json");
    let Ok(text) = fs::read_to_string(&metadata_path) else {
        return Vec::new();
    };
    let Ok(json): Result<serde_json::Value, _> = serde_json::from_str(&text) else {
        eprintln!(
            "warning: could not parse {} as JSON; skipping manifest deps",
            metadata_path.display()
        );
        return Vec::new();
    };
    let mut deps: Vec<DeclaredDependency> = Vec::new();
    for (key, optional) in [("dependencies", false), ("optional_dependencies", true)] {
        let Some(arr) = json.get(key).and_then(|v| v.as_array()) else {
            continue;
        };
        for entry in arr {
            // Basecamp 0.3.0+ accepts both `"name"` and
            // `{"name": …, "version": …, "signer": …}` entries; only the name
            // matters for resolving a flake to install.
            let name = entry
                .as_str()
                .or_else(|| entry.get("name").and_then(|n| n.as_str()))
                .map(str::trim)
                .filter(|n| !n.is_empty());
            match name {
                Some(name) if !deps.iter().any(|d| d.name == name) => {
                    deps.push(DeclaredDependency {
                        name: name.to_string(),
                        optional,
                    });
                }
                Some(_) => {}
                None => eprintln!(
                    "warning: {} has a `{key}` entry without a name ({entry}); \
                     it names no module, so it is skipped (packaging rejects it too)",
                    metadata_path.display()
                ),
            }
        }
    }
    deps
}

/// One entry of a `metadata.json` `dependencies` / `optional_dependencies`
/// array. A name listed under both counts as required.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeclaredDependency {
    name: String,
    optional: bool,
}

/// Resolve dependencies declared in project sources' `metadata.json` into
/// new `[modules]` entries with `role = Dependency`. Returns only
/// the entries that need to be *added* to `captured` — names already in
/// `captured` (any role) are silently skipped.
///
/// Fails fast if any declared dep name can't be resolved through:
/// 1. an existing entry in `captured` (any role) — V-4 fix,
/// 2. the basecamp preinstall list,
/// 3. the declaring source's own `flake.lock` input of the same name,
/// 4. the scaffold-default `BASECAMP_DEPENDENCIES` pin table.
///
/// No warn-and-skip path for required deps: if nothing resolves, the capture
/// is aborted with a targeted error naming both user-side fixes. An
/// `optional_dependencies` entry that does not resolve is skipped with a note —
/// basecamp loads the module without it.
fn resolve_manifest_dependencies(
    project_sources: &[BasecampSource],
    captured: &std::collections::BTreeMap<String, ModuleEntry>,
) -> DynResult<std::collections::BTreeMap<String, ModuleEntry>> {
    // Union of declared dep names across project sources, annotated with the
    // declaring source's flake ref (for error messages) and local path (used
    // to consult that source's own flake.lock).
    let mut declared: std::collections::BTreeMap<String, (String, Option<PathBuf>, bool)> =
        std::collections::BTreeMap::new();
    for src in project_sources {
        let via = flake_ref(src);
        let local_path = match src {
            BasecampSource::Flake(f) => flake_path_prefix(f).map(PathBuf::from),
            BasecampSource::Path(_) => None,
        };
        for dep in read_source_metadata_dependencies(src) {
            let slot = declared
                .entry(dep.name)
                .or_insert_with(|| (via.clone(), local_path.clone(), dep.optional));
            // Required anywhere wins over optional elsewhere — and the source
            // that requires it is the one to resolve through and to blame.
            if slot.2 && !dep.optional {
                *slot = (via.clone(), local_path.clone(), false);
            }
        }
    }

    let mut new_entries: std::collections::BTreeMap<String, ModuleEntry> =
        std::collections::BTreeMap::new();
    let mut unresolved: Vec<(String, String)> = Vec::new();
    let mut retired: Vec<(String, String, &str)> = Vec::new();

    for (name, (via, local_path, optional)) in declared {
        if captured.contains_key(&name) {
            continue;
        }
        if BASECAMP_PREINSTALLED_MODULES.iter().any(|m| *m == name) {
            continue;
        }
        if let Some((_, why)) = RETIRED_PREINSTALLED_MODULES
            .iter()
            .find(|(m, _)| *m == name)
        {
            if optional {
                println!(
                    "note: optional dependency `{name}` (declared by `{via}`) is no longer a \
                     basecamp package ({why}); skipping it."
                );
            } else {
                retired.push((name, via, *why));
            }
            continue;
        }
        if let Some(path) = &local_path {
            if let Some(resolved) = resolve_dep_from_project_flake_lock(path, &name) {
                new_entries.insert(
                    name.clone(),
                    ModuleEntry {
                        flake: resolved,
                        role: ModuleRole::Dependency,
                        standalone_app: None,
                    },
                );
                continue;
            }
        }
        if let Some((_, flake_ref)) = BASECAMP_DEPENDENCIES.iter().find(|(n, _)| *n == name) {
            new_entries.insert(
                name.clone(),
                ModuleEntry {
                    flake: (*flake_ref).to_string(),
                    role: ModuleRole::Dependency,
                    standalone_app: None,
                },
            );
            continue;
        }
        if optional {
            println!(
                "note: optional dependency `{name}` (declared by `{via}`) has no known flake; \
                 skipping it. Add [modules.{name}] with role = \"dependency\" to install it."
            );
            continue;
        }
        unresolved.push((name, via));
    }

    // A name an older basecamp bundled has no flake to capture and no rev to
    // pin, so the generic fixes below would be dead ends; the fix is in the
    // declaring module's own metadata.json.
    if !retired.is_empty() {
        let mut msg = String::from(
            "module dependencies on packages basecamp no longer ships (declared in \
             metadata.json):\n",
        );
        for (name, via, why) in &retired {
            msg.push_str(&format!("  - `{name}` declared by `{via}`: {why}\n"));
        }
        msg.push_str(&format!(
            "Remove them from `dependencies` in that module's metadata.json and rebuild it \
             with `logos-module-builder` {DEFAULT_MODULE_BUILDER_RELEASE}.\n"
        ));
        msg.push_str(COMPAT_DOCS_BREADCRUMB);
        msg.push('\n');
        bail!("{msg}");
    }

    if !unresolved.is_empty() {
        let mut msg = String::from(
            "unresolved module dependencies (declared in metadata.json but not resolvable):\n",
        );
        for (name, via) in &unresolved {
            msg.push_str(&format!("  - `{name}` declared by `{via}`\n"));
        }
        msg.push_str(
            "Either:\n  \
             (a) capture the module as a project source: `basecamp modules --flake <ref>#lgx`, or\n  \
             (b) add an explicit entry to scaffold.toml:\n      \
             [modules.<name>]\n      \
             flake = \"<ref>#lgx\"\n      \
             role = \"dependency\"\n",
        );
        msg.push_str(COMPAT_DOCS_BREADCRUMB);
        msg.push('\n');
        bail!("{msg}");
    }

    Ok(new_entries)
}

/// Pure replay of the `[modules]` project and dependency entries into every
/// seeded profile. Dependencies build first (fail-fast on a broken companion
/// pin, before we invest time on project sources). If state has no captured
/// sources, transparently invokes `basecamp modules` in auto-discover mode
/// and reloads state, then proceeds.
///
/// No CLI source flags (`--flake`/`--path`/`--profile`) — the source set
/// lives in state, managed by `basecamp modules`. No selective profile
/// installs either (KISS); install overwrites both profiles in one pass.
fn cmd_basecamp_install(project: Project, probe: &dyn LgxFlakeProbe) -> DynResult<()> {
    let state = load_setup_state(&project)?;

    // Nix preflight comes after the setup-state guard so a user without
    // nix who hasn't run `basecamp setup` still gets the more specific
    // "run basecamp setup" hint first.
    ensure_nix_present()?;

    // If scaffold.toml has no captured modules, run `modules` in
    // auto-discover mode transparently, then reload the project config.
    let project = if total_captured_modules(&project) == 0 {
        println!("no modules captured yet; running `basecamp modules` for you");
        cmd_basecamp_modules(project.clone(), Vec::new(), Vec::new(), false, probe)?;
        let cfg_text = fs::read_to_string(project.root.join("scaffold.toml"))
            .context("re-read scaffold.toml after auto-capture")?;
        let cfg = crate::config::parse_config(&cfg_text)?;
        Project {
            root: project.root,
            config: cfg,
        }
    } else {
        project
    };

    let (cache_root, _) = resolve_cache_root(&project)?;
    let lgx_cache = cache_root.join("basecamp/lgx-links");
    fs::create_dir_all(&lgx_cache).with_context(|| format!("create {}", lgx_cache.display()))?;

    let profiles_root = project.root.join(BASECAMP_PROFILES_REL);
    let target_profiles: Vec<String> = vec![
        BASECAMP_PROFILE_ALICE.to_string(),
        BASECAMP_PROFILE_BOB.to_string(),
    ];

    // Deps-first build order. fail-fast: a broken companion pin surfaces
    // before we invest nix build time on the dev's own modules.
    let basecamp_repo = project.config.basecamp_repo.as_ref();
    let ordered = apply_module_attr_for_stack(captured_sources_deps_first(&project), basecamp_repo);
    if ordered.is_empty() {
        bail!(
            "no modules captured after auto-discovery; \
             run `basecamp modules --flake <ref>#lgx` to supply sources explicitly"
        );
    }

    println!("installing {} module(s) (deps first):", ordered.len());
    for src in &ordered {
        println!("  - {}", flake_ref(src));
    }

    let lgx_files = collect_lgx_files(&project.root, &ordered, &lgx_cache)?;
    if lgx_files.is_empty() {
        bail!("no .lgx files produced by the captured sources");
    }

    run_lgpm_install(
        &state.lgpm_bin,
        &profiles_root,
        &target_profiles,
        &lgx_files,
        basecamp_repo,
        true,
    )?;

    println!("install complete");
    Ok(())
}

/// Materialize every source into its `.lgx` files in the given cache dir. When
/// building a sub-flake, add `--override-input <sibling-dirname> path:<sibling>`
/// for every other path-flake sibling in `sources` so local edits in one
/// sub-flake flow into its dependents instead of pulling the sibling's master
/// branch from the network. Assumes the developer's layout matches flake input
/// names to sibling directory names (the scaffold convention for multi-flake
/// module repos).
fn collect_lgx_files(
    project_root: &Path,
    sources: &[BasecampSource],
    lgx_cache: &Path,
) -> DynResult<Vec<PathBuf>> {
    let mut out = Vec::new();
    for src in sources {
        let overrides = match src {
            BasecampSource::Flake(target_ref) => {
                resolve_sibling_overrides(src, sources, target_ref)
            }
            BasecampSource::Path(_) => Vec::new(),
        };
        out.extend(materialize_lgx_files(
            project_root,
            src,
            lgx_cache,
            &overrides,
        )?);
    }
    Ok(out)
}

/// Compute the sibling `--override-input` flags for a flake source, filtered
/// down to inputs the target flake actually declares. Shared by `install` and
/// `build-portable` so both commands stay in sync on the override rules and
/// the "skipped override" warning format.
///
/// On `flake_declared_inputs` failure (malformed flake, transient nix issue),
/// returns the unfiltered list — nix will warn on unknown inputs rather than
/// fail the build.
fn resolve_sibling_overrides(
    src: &BasecampSource,
    all: &[BasecampSource],
    target_ref: &str,
) -> Vec<(String, String)> {
    let mut overrides = sibling_overrides_for(src, all);
    if overrides.is_empty() {
        return overrides;
    }
    if let Ok(declared) = flake_declared_inputs(target_ref) {
        let before = overrides.clone();
        overrides = retain_declared_overrides(overrides, &declared);
        for (name, value) in &before {
            if !overrides.iter().any(|(n, _)| n == name) {
                eprintln!(
                    "warning: skipping sibling override `{name}` -> `{value}`: \
                     not declared as an input of `{target_ref}`"
                );
            }
        }
    }
    overrides
}

/// Drop overrides for input names that aren't in `declared`. Pure function so
/// tests can exercise the filter without shelling out to nix.
fn retain_declared_overrides(
    overrides: Vec<(String, String)>,
    declared: &std::collections::HashSet<String>,
) -> Vec<(String, String)> {
    overrides
        .into_iter()
        .filter(|(name, _)| declared.contains(name))
        .collect()
}

/// Names of the inputs declared by `flake_ref`'s root flake. Implemented via
/// `nix flake metadata --json` — lighter than `nix eval` since it only reads
/// the lockfile / flake.nix inputs block, not any package expressions.
fn flake_declared_inputs(flake_ref: &str) -> DynResult<std::collections::HashSet<String>> {
    // `nix flake metadata` rejects fragments (`path:/p#lgx` → "unexpected fragment
    // 'lgx' in flake reference"). Strip anything after `#` so we hand it just the
    // flake itself.
    let bare = flake_ref.split_once('#').map_or(flake_ref, |(b, _)| b);
    let out = Command::new("nix")
        .arg("flake")
        .arg("metadata")
        .arg("--json")
        .arg(bare)
        .output()
        .with_context(|| format!("spawn nix flake metadata {bare}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "nix flake metadata {flake_ref} failed ({}): {}",
            out.status,
            stderr.trim()
        );
    }
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("parse nix flake metadata JSON")?;
    let inputs = json
        .pointer("/locks/nodes/root/inputs")
        .and_then(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    Ok(inputs)
}

/// Rewrite user-supplied plain-relative and absolute filesystem flake refs to
/// the `path:<abs>#attr` form the resolver and sibling-override logic expect.
/// Refs already carrying a scheme (`path:`, `github:`, `git+`, `http[s]:`,
/// `gitlab:`) pass through untouched.
///
/// Without this normalization, `--flake ./sub#lgx` would end up in the
/// resolver as-is; `sibling_overrides_for` only matches `path:` refs, so
/// sibling inputs silently wouldn't be auto-overridden, and `build-portable`'s
/// cwd-override would fall through to the project root instead of the flake
/// directory. Normalizing at the command boundary keeps the downstream
/// code paths uniform.
fn normalize_flake_ref(project_root: &Path, flake_ref: &str) -> String {
    if flake_ref.starts_with("github:")
        || flake_ref.starts_with("git+")
        || flake_ref.starts_with("http:")
        || flake_ref.starts_with("https:")
        || flake_ref.starts_with("gitlab:")
        || flake_ref.starts_with("sourcehut:")
    {
        return flake_ref.to_string();
    }
    // `path:./sub#attr` or `path:.#attr`: relative to project_root. Absolutize
    // so downstream consumers (sibling-override, nix build cwd, metadata read)
    // see a single uniform `path:<abs>#attr` shape regardless of whether the
    // ref was persisted in relative form.
    if let Some(rest) = flake_ref.strip_prefix("path:") {
        let (path_part, frag) = rest.split_once('#').unwrap_or((rest, ""));
        if path_part.starts_with('/') {
            return flake_ref.to_string();
        }
        let raw = project_root.join(path_part);
        let canon = raw.canonicalize().unwrap_or(raw);
        return if frag.is_empty() {
            format!("path:{}", canon.display())
        } else {
            format!("path:{}#{}", canon.display(), frag)
        };
    }
    let (path_part, frag) = flake_ref.split_once('#').unwrap_or((flake_ref, ""));
    let raw = if path_part.starts_with('/') {
        PathBuf::from(path_part)
    } else {
        project_root.join(path_part)
    };
    let canon = raw.canonicalize().unwrap_or(raw);
    if frag.is_empty() {
        format!("path:{}", canon.display())
    } else {
        format!("path:{}#{}", canon.display(), frag)
    }
}

/// Inverse of `normalize_flake_ref` for storage: if `flake_ref` is a
/// `path:<abs>` ref pointing inside `project_root`, rewrite it to the
/// relative `path:./<rel>` (or `path:.` for root) form so a committed
/// `scaffold.toml` stays portable across clones. Non-path refs and
/// out-of-project absolute paths pass through untouched.
fn relativize_flake_ref(project_root: &Path, flake_ref: &str) -> String {
    let Some(rest) = flake_ref.strip_prefix("path:") else {
        return flake_ref.to_string();
    };
    let (path_part, frag) = rest.split_once('#').unwrap_or((rest, ""));
    if !path_part.starts_with('/') {
        return flake_ref.to_string();
    }
    let abs = PathBuf::from(path_part);
    let canon_abs = abs.canonicalize().unwrap_or(abs);
    let canon_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let Ok(rel) = canon_abs.strip_prefix(&canon_root) else {
        return flake_ref.to_string();
    };
    let rel_display = if rel.as_os_str().is_empty() {
        ".".to_string()
    } else {
        format!("./{}", rel.display())
    };
    if frag.is_empty() {
        format!("path:{rel_display}")
    } else {
        format!("path:{rel_display}#{frag}")
    }
}

/// Extract the absolute path from a `path:<abs>#attr` flake ref. Returns `None`
/// for non-path refs (`github:`, `git+`, etc.) — we can't safely override those
/// with a local path without user intent.
fn flake_path_prefix(flake_ref: &str) -> Option<&str> {
    let rest = flake_ref.strip_prefix("path:")?;
    let end = rest.find('#').unwrap_or(rest.len());
    Some(&rest[..end])
}

/// First path component of a relative subpath, e.g. `"cache"` for
/// `"cache/basecamp"`. Returns `None` if the path is empty or absolute.
fn first_path_component(rel: &str) -> Option<String> {
    Path::new(rel).components().find_map(|c| match c {
        Component::Normal(s) => s.to_str().map(|s| s.to_string()),
        _ => None,
    })
}

/// Compute the sibling-overrides list for `target`: collect every other
/// path-flake in `all` sharing `target`'s parent directory, then delegate to
/// `probe_sibling_overrides` to parse `target`'s own `flake.nix` and key
/// each override by the declared input name (not the sibling directory
/// name). This matters when the user's flake uses
/// `inputs.<snake>.url = "path:../<kebab>"` — the dir and input names
/// differ, and keying by dirname produces a nix `non-existent input`
/// warning plus a silently-unresolved original path.
fn sibling_overrides_for(target: &BasecampSource, all: &[BasecampSource]) -> Vec<(String, String)> {
    let BasecampSource::Flake(target_ref) = target else {
        return Vec::new();
    };
    let Some(target_abs) = flake_path_prefix(target_ref) else {
        return Vec::new();
    };
    let target_dir = Path::new(target_abs);
    let Some(target_parent) = target_dir.parent() else {
        return Vec::new();
    };

    let mut sibling_paths: Vec<PathBuf> = Vec::new();
    for other in all {
        let BasecampSource::Flake(other_ref) = other else {
            continue;
        };
        if other_ref == target_ref {
            continue;
        }
        let Some(other_abs) = flake_path_prefix(other_ref) else {
            continue;
        };
        let other_path = Path::new(other_abs);
        if other_path.parent() != Some(target_parent) {
            continue;
        }
        sibling_paths.push(other_path.to_path_buf());
    }

    let sibling_refs: Vec<&Path> = sibling_paths.iter().map(|p| p.as_path()).collect();
    let mut out = probe_sibling_overrides(target_dir, &sibling_refs);
    out.sort();
    out
}

/// Basecamp's data-tree root for a profile: the directory it reads
/// `modules/`, `plugins/`, `module_data/` and `logs/` from. Under
/// `XDG_DATA_HOME` so the XDG isolation in `launch_env` covers it on hosts that
/// honor XDG; `launch` additionally exports it verbatim as `LOGOS_USER_DIR` for
/// the hosts that don't.
///
/// This is the *reader* side of the layout — install targets, module counts and
/// manifest checks all resolve through here so the knowledge lives in one
/// place. `set_module_root_env` deliberately builds the exported value through
/// its own join chain instead of calling this: keeping the exporter and the
/// reader independent is what lets
/// `set_module_root_env_defaults_to_the_dir_install_writes_into` catch a depth
/// change on either side.
fn profile_module_root(profile_dir: &Path, basecamp_repo: Option<&RepoRef>) -> PathBuf {
    profile_dir
        .join("xdg-data")
        .join(basecamp_xdg_subpath(basecamp_repo))
}

/// `(modules_dir, plugins_dir)` under a profile's `XDG_DATA_HOME`. Pinning this
/// to one place keeps the layout knowledge from drifting between install/launch.
fn profile_modules_and_plugins(
    profiles_root: &Path,
    name: &str,
    basecamp_repo: Option<&RepoRef>,
) -> (PathBuf, PathBuf) {
    let xdg_app = profile_module_root(&profiles_root.join(name), basecamp_repo);
    (
        xdg_app.join(BASECAMP_BASE_DIR_MODULES),
        xdg_app.join(BASECAMP_BASE_DIR_PLUGINS),
    )
}

/// Install every lgx file into every target profile via lgpm. `announce = true`
/// prints per-file progress (install path); `false` is silent (launch replay).
fn run_lgpm_install(
    lgpm_bin: &str,
    profiles_root: &Path,
    profiles: &[String],
    lgx_files: &[PathBuf],
    basecamp_repo: Option<&RepoRef>,
    announce: bool,
) -> DynResult<()> {
    for name in profiles {
        let (modules_dir, plugins_dir) =
            profile_modules_and_plugins(profiles_root, name, basecamp_repo);
        fs::create_dir_all(&modules_dir)
            .with_context(|| format!("create {}", modules_dir.display()))?;
        fs::create_dir_all(&plugins_dir)
            .with_context(|| format!("create {}", plugins_dir.display()))?;
        for lgx in lgx_files {
            if announce {
                println!("installing {} into {}", lgx.display(), name);
            }
            let args = lgpm_install_args(&modules_dir, &plugins_dir, lgx);
            let label = format!("lgpm install {} into {}", lgx.display(), name);
            // Captured rather than streamed: `lgpm install` prints a couple of
            // lines, and having them in hand is what lets a known upstream
            // failure become a targeted hint instead of a bare exit status.
            // `--print-output` still gets the raw lines, so nothing a CI log
            // used to carry is lost.
            let captured =
                run_capture(Command::new(lgpm_bin).args(&args), &label).map_err(|err| {
                    match lgpm_install_hint(&err) {
                        Some(hint) => err.context(hint),
                        None => err,
                    }
                })?;
            if print_output_enabled() {
                print!("{}", captured.stdout);
                eprint!("{}", captured.stderr);
            }
        }
    }
    Ok(())
}

/// Used by launch replay: build lgx files from the captured modules in
/// `[modules]` and hand them to lgpm for the given profile(s).
/// No-op if no modules are captured. Dependencies build before project
/// sources so a broken companion pin surfaces before we invest nix build
/// time on the dev's own modules.
fn install_sources_into_profiles(
    project: &Project,
    state: &BasecampState,
    cache_root: &Path,
    profiles_root: &Path,
    profiles: &[String],
) -> DynResult<()> {
    let basecamp_repo = project.config.basecamp_repo.as_ref();
    let ordered = apply_module_attr_for_stack(captured_sources_deps_first(project), basecamp_repo);
    if ordered.is_empty() {
        return Ok(());
    }
    let lgx_cache = cache_root.join("basecamp/lgx-links");
    fs::create_dir_all(&lgx_cache).with_context(|| format!("create {}", lgx_cache.display()))?;
    let lgx_files = collect_lgx_files(&project.root, &ordered, &lgx_cache)?;
    run_lgpm_install(
        &state.lgpm_bin,
        profiles_root,
        profiles,
        &lgx_files,
        basecamp_repo,
        false,
    )
}

/// Build the argv (after the binary) for `lgpm install --file <lgx>` with the given
/// modules/plugins dirs. Lifted to a pure function so tests can pin the shape.
fn lgpm_install_args(
    modules_dir: &Path,
    plugins_dir: &Path,
    lgx: &Path,
) -> Vec<std::ffi::OsString> {
    vec![
        "--modules-dir".into(),
        modules_dir.as_os_str().to_owned(),
        "--ui-plugins-dir".into(),
        plugins_dir.as_os_str().to_owned(),
        "install".into(),
        "--file".into(),
        lgx.as_os_str().to_owned(),
    ]
}

/// Map a known `lgpm install` failure onto an actionable hint, or `None` when
/// the failure isn't one scaffold can say anything useful about (then the
/// captured stderr speaks for itself).
///
/// Every case below is a contract mismatch between the `.lgx` and the pinned
/// `lgpm`, not a bug in the module — and no error names the fix, so the raw
/// message sends people looking in the wrong place.
fn lgpm_install_hint(err: &anyhow::Error) -> Option<&'static str> {
    let text = err
        .downcast_ref::<crate::error::CommandFailed>()
        .map(|failed| format!("{}\n{}", failed.stderr, failed.stdout))
        .unwrap_or_else(|| err.to_string());

    // Match the hash signal specifically, not the `Package validation failed:`
    // prefix it happens to arrive under. That prefix is liblgx's banner for
    // *every* structural rejection — a truncated archive, a bad variant tree,
    // `Manifest: 'name' field is empty` — and answering all of them with "your
    // package predates content hashes" points people at a rebuild that fixes
    // nothing. Observed verbatim from the pinned `lgpm`:
    //   Package validation failed: Missing content hashes in manifest
    //   Package validation failed: Manifest: 'name' field is empty
    // Only the first is a pin-set mismatch scaffold can explain; the rest are
    // package bugs whose own stderr is already the better message.
    if text.contains("content hashes") {
        // liblgx validates structure + Merkle content hashes on install under
        // every signature policy (`--allow-unsigned` included). Packages from
        // pre-0.2 module tooling carry no hashes at all.
        return Some(
            "this `.lgx` predates the content hashes the pinned `lgpm` validates on install. \
             Rebuild the module with `logos-module-builder` 0.3.3 (or bundle it with \
             `nix-bundle-lgx`), or pin an `[modules.<name>].flake` rev that does. \
             Overriding `[repos.lgpm].pin` to a pre-validation rev is not a fix: basecamp \
             0.4.0 re-hashes every installed package before it loads it.",
        );
    }
    if text.contains("Forbidden root entry") {
        // The reverse skew: the package is *newer* than the installer. An lgpm
        // older than basecamp 0.3.0's rejects the `assets/` directory (package
        // icons) that `logos-module-builder` 0.3.x adds at the archive root.
        // Only reachable with a hand-pinned old `lgpm`.
        return Some(
            "this `.lgx` carries a root entry the pinned `lgpm` does not know — it was built \
             by newer module tooling than the installer. Run `logos-scaffold basecamp doctor` \
             and move `[repos.basecamp]` / `[repos.lgpm]` back to scaffold's default pin set.",
        );
    }
    // `does not contain variant` is the error line; a dev `lgpm` that finds the
    // portable variant replaces it with "This is a dev build, which installs
    // only '-dev' variants…", but its stderr warning (`has no variant matching
    // this platform`) is printed in both cases.
    if text.contains("does not contain variant")
        || text.contains("has no variant matching this platform")
        || text.contains("installs only '-dev' variants")
    {
        // The dev stack accepts `<host>-dev` variants, the portable stack bare
        // `<host>` ones; a mismatch here means the module was built for the
        // other stack.
        return Some(
            "the `.lgx` has no variant for this stack — a dev basecamp loads `<host>-dev` \
             variants and a portable one loads bare `<host>` variants. Rebuild with the \
             matching flake output (`#lgx` for dev, `#lgx-portable` for portable) or align \
             `[repos.basecamp].attr`.",
        );
    }
    None
}

/// Produce the list of `.lgx` files referenced by a given source.
/// For `Path`, expects a single `.lgx` file — directories are rejected.
/// For `Flake`, runs `nix build <ref>` and collects `*.lgx` at the build result root.
fn materialize_lgx_files(
    project_root: &Path,
    src: &BasecampSource,
    cache: &Path,
    overrides: &[(String, String)],
) -> DynResult<Vec<PathBuf>> {
    match src {
        BasecampSource::Path(p) => {
            let pb = PathBuf::from(p);
            if pb.is_file() && pb.extension().is_some_and(|e| e == "lgx") {
                return Ok(vec![pb]);
            }
            bail!("path `{}` is not a .lgx file", pb.display());
        }
        BasecampSource::Flake(flake_ref) => {
            let link = cache.join(flake_out_link_name(flake_ref));
            let mut cmd = Command::new("nix");
            cmd.arg("build").arg(flake_ref);
            for (name, value) in overrides {
                cmd.arg("--override-input").arg(name).arg(value);
            }
            cmd.arg("--out-link").arg(&link);
            let log = derive_log_path(project_root, "install");
            run_logged(&mut cmd, &format!("building {flake_ref}"), &log)?;
            list_lgx(&link)
        }
    }
}

/// Out-link filename for a user-supplied flake ref. Slugified for readability, with a
/// short hash suffix so two refs that slugify the same don't clobber each other's build.
/// Uses FNV-1a 64-bit so the suffix is deterministic across Rust versions — unlike
/// `DefaultHasher`, which may rehash differently between releases and invalidate
/// persisted `result` symlinks under the nix store after a compiler bump.
fn flake_out_link_name(flake_ref: &str) -> String {
    let slug: String = flake_ref
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let hash = fnv1a_64(flake_ref.as_bytes());
    format!("{slug}-{hash:016x}-result")
}

/// FNV-1a 64-bit. Stable, dependency-free, good enough for collision-avoidance
/// on short slugs. Not cryptographic.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

fn list_lgx(dir: &Path) -> DynResult<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry.with_context(|| format!("read entry in {}", dir.display()))?;
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|e| e == "lgx") {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

struct NixLgxProbe;

impl LgxFlakeProbe for NixLgxProbe {
    fn package_names(
        &self,
        flake_ref: &str,
        overrides: &[(String, String)],
    ) -> DynResult<Vec<String>> {
        let target = format!("{flake_ref}#packages.{}", nix_current_system());
        let mut cmd = Command::new("nix");
        cmd.arg("eval")
            .arg("--json")
            .arg("--apply")
            .arg("x: builtins.attrNames x")
            .arg(&target);
        for (name, value) in overrides {
            cmd.arg("--override-input").arg(name).arg(value);
        }
        let out = cmd
            .output()
            .with_context(|| format!("spawn nix eval {target}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            // A flake with no `packages.<system>` attribute is a normal resolver case
            // (e.g., a project whose flake only exposes devShells). Treat as empty.
            // Anything else — lockfile errors, syntax errors, network failures —
            // must propagate so the user sees the real reason instead of the generic
            // "no .lgx sources found" fallback.
            if stderr.contains("does not provide attribute") || stderr.contains("missing attribute")
            {
                return Ok(Vec::new());
            }
            bail!(
                "nix eval {target} failed ({}): {}\n{}",
                out.status,
                stderr.trim(),
                COMPAT_DOCS_BREADCRUMB,
            );
        }
        let text = String::from_utf8(out.stdout).context("nix eval output not utf-8")?;
        let names: Vec<String> =
            serde_json::from_str(text.trim()).context("parse nix eval JSON")?;
        Ok(names)
    }
}

fn nix_current_system() -> &'static str {
    if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "aarch64-darwin"
        } else {
            "x86_64-darwin"
        }
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-linux"
    } else {
        "x86_64-linux"
    }
}

/// A `modules/<name>/manifest.json` whose `main` object lacks the expected
/// variant key for the current platform + stack. Basecamp's variant resolver
/// will silently hang on first click when loading such a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManifestVariantIssue {
    pub(crate) profile: String,
    pub(crate) module_name: String,
    pub(crate) available_variants: Vec<String>,
}

/// Count installed modules under
/// `<profile_dir>/xdg-data/<xdg_subpath>/modules/`. Returns 0 if
/// the dir doesn't exist yet.
pub(crate) fn count_installed_modules(
    profile_dir: &Path,
    basecamp_repo: Option<&RepoRef>,
) -> usize {
    let modules_root =
        profile_module_root(profile_dir, basecamp_repo).join(BASECAMP_BASE_DIR_MODULES);
    let Ok(entries) = fs::read_dir(&modules_root) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.path().is_dir() && !is_hidden_entry(e))
        .count()
}

/// `lgpm` stages a reinstall in `.lgpm-staging-*` / `.lgpm-retired-*`
/// siblings of the module directories and can leave them behind when an
/// install fails. Basecamp ignores hidden entries, so scaffold's per-profile
/// module walks must too, or a failed install shows up as an extra module.
fn is_hidden_entry(entry: &fs::DirEntry) -> bool {
    entry.file_name().to_string_lossy().starts_with('.')
}

/// Walk `<profile_dir>/xdg-data/<xdg_subpath>/modules/*/manifest.json` and
/// flag modules missing the expected variant key for the current platform.
/// Non-blocking: callers decide whether to warn or fail based on the returned
/// issues. Silent on parse errors / missing files (not the check's job to police).
pub(crate) fn check_manifest_variants(
    profile_dir: &Path,
    profile_name: &str,
    expected_variant: &str,
    basecamp_repo: Option<&RepoRef>,
) -> Vec<ManifestVariantIssue> {
    let modules_root =
        profile_module_root(profile_dir, basecamp_repo).join(BASECAMP_BASE_DIR_MODULES);
    let Ok(entries) = fs::read_dir(&modules_root) else {
        return Vec::new();
    };
    let mut issues = Vec::new();
    for entry in entries.flatten() {
        let module_dir = entry.path();
        if !module_dir.is_dir() || is_hidden_entry(&entry) {
            continue;
        }
        let manifest_path = module_dir.join("manifest.json");
        let Ok(text) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(json): Result<serde_json::Value, _> = serde_json::from_str(&text) else {
            continue;
        };
        let name = json
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| {
                module_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("<unknown>")
                    .to_string()
            });
        let main = json.get("main");
        let available: Vec<String> = match main {
            Some(serde_json::Value::Object(m)) => m.keys().cloned().collect(),
            // `main` might be a plain string (single-platform modules) —
            // not variant-keyed, can't reason about -dev presence.
            _ => continue,
        };
        if !available.is_empty() && !available.iter().any(|k| k.as_str() == expected_variant) {
            issues.push(ManifestVariantIssue {
                profile: profile_name.to_string(),
                module_name: name,
                available_variants: available,
            });
        }
    }
    issues
}

/// Sources `basecamp modules` would auto-discover today but which aren't
/// captured in `[modules]`. Used by `doctor` to flag missing captures without running
/// the real capture. The reverse direction (captured-but-not-discovered) is
/// intentionally not reported: explicitly captured sources (e.g. `--path` to
/// a nix store, a github ref outside the project tree) are never
/// auto-discoverable, and flagging them produced noisy false positives.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ModuleDriftReport {
    pub(crate) discovered_not_captured: Vec<BasecampSource>,
}

/// Run `basecamp modules` auto-discovery as a dry-run and diff the project
/// sources it would find against `[modules]` entries with
/// `role = "project"`. Dependencies are not considered here — if a project
/// source is captured, `basecamp modules` resolves its deps deterministically
/// at capture time, so any dep drift surfaces via the modules command itself
/// rather than via this doctor row.
pub(crate) fn compute_module_drift(project: &Project) -> DynResult<ModuleDriftReport> {
    let discovered_project = discover_project_sources(project, &NixLgxProbe).unwrap_or_default();

    // Compare on the normalized (absolutized) form. `basecamp modules`
    // persists in-project sources relatively (`path:.#lgx`) so a committed
    // scaffold.toml stays portable, while discovery yields the absolute
    // `path:/abs/root#lgx`. Comparing the raw strings made every in-project
    // flake look permanently uncaptured.
    let captured_flakes: std::collections::HashSet<String> = project
        .config
        .modules
        .values()
        .filter(|e| e.role == ModuleRole::Project)
        .map(|e| normalize_flake_ref(&project.root, &e.flake))
        .collect();

    let mut discovered_not_captured: Vec<BasecampSource> = discovered_project
        .into_iter()
        .filter(|src| !captured_flakes.contains(&flake_ref(src)))
        .collect();
    discovered_not_captured.sort_by_key(flake_ref);

    Ok(ModuleDriftReport {
        discovered_not_captured,
    })
}

/// `basecamp doctor` entry point. Builds a scaffold `DoctorReport` containing
/// only basecamp-specific rows (captured modules summary, manifest variant
/// check, module-set drift) and prints/serializes it via the shared doctor
/// formatting helpers.
///
/// Intentionally separate from top-level `logos-scaffold doctor` so basecamp
/// remains a self-contained subcommand surface.
fn cmd_basecamp_doctor(project: Project, as_json: bool) -> DynResult<()> {
    use crate::commands::doctor::{finalize_report, print_report};
    use crate::model::CheckStatus;

    if as_json {
        crate::process::set_command_echo(false);
    }

    let mut rows = Vec::new();
    push_basecamp_doctor_rows(&project, &mut rows);

    // If there are no rows at all, state is absent or empty. Emit a Warn
    // row — `print_rows` only surfaces remediation lines for Warn/Fail,
    // so a Pass row would suppress the "run basecamp setup" hint and
    // leave the user with a contradictory PASS-with-remediation line.
    if rows.is_empty() {
        rows.push(crate::model::CheckRow {
            status: CheckStatus::Warn,
            name: "basecamp state".to_string(),
            detail: "not set up yet (no basecamp.state)".to_string(),
            remediation: Some("run `logos-scaffold basecamp setup`".to_string()),
        });
    }

    let report = finalize_report(rows);

    if as_json {
        crate::process::set_command_echo(true);
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_report(&report);
    }

    if report.summary.fail > 0 {
        bail!("basecamp doctor reported FAIL checks");
    }
    Ok(())
}

/// Build the basecamp-specific doctor rows: captured modules summary (each
/// source's flake ref + commit/tag + installed api headers), manifest variant
/// checks per seeded profile, and a missing-module drift check against
/// auto-discovery. No-op when neither `basecamp.state` nor
/// `[modules]` carries anything.
fn push_basecamp_doctor_rows(project: &Project, rows: &mut Vec<crate::model::CheckRow>) {
    use crate::model::{CheckRow, CheckStatus};

    let state_path = project.root.join(BASECAMP_STATE_REL);
    let state = read_basecamp_state(&state_path).unwrap_or_default();
    let module_count = total_captured_modules(project);
    if state.basecamp_bin.is_empty() && state.lgpm_bin.is_empty() && module_count == 0 {
        return;
    }

    let profiles_root = project.root.join(BASECAMP_PROFILES_REL);
    let basecamp_repo = project.config.basecamp_repo.as_ref();
    // Setup-level rows: the two binaries `basecamp setup` builds and the two
    // profiles it seeds. Without these a green `setup` produced a doctor with
    // no PASS rows at all, so a user had no way to confirm setup actually
    // landed before moving on to `modules` / `install`.
    if let Some((component, stale)) = stale_setup(project, &state) {
        rows.push(CheckRow {
            status: CheckStatus::Warn,
            name: format!("{component} build pin"),
            detail: stale,
            remediation: Some("run `logos-scaffold basecamp setup`".to_string()),
        });
    }
    for (label, recorded) in [
        ("basecamp binary", state.basecamp_bin.as_str()),
        ("lgpm binary", state.lgpm_bin.as_str()),
    ] {
        if recorded.is_empty() {
            rows.push(CheckRow {
                status: CheckStatus::Fail,
                name: label.to_string(),
                detail: "not recorded in .scaffold/state/basecamp.state".to_string(),
                remediation: Some("run `logos-scaffold basecamp setup`".to_string()),
            });
        } else if Path::new(recorded).exists() {
            rows.push(CheckRow {
                status: CheckStatus::Pass,
                name: label.to_string(),
                detail: format!("found {recorded}"),
                remediation: None,
            });
        } else {
            rows.push(CheckRow {
                status: CheckStatus::Fail,
                name: label.to_string(),
                detail: format!("recorded at {recorded} but the path is missing"),
                remediation: Some("run `logos-scaffold basecamp setup` to rebuild it".to_string()),
            });
        }
    }

    for profile in [BASECAMP_PROFILE_ALICE, BASECAMP_PROFILE_BOB] {
        let profile_dir = profiles_root.join(profile);
        if profile_dir.is_dir() {
            rows.push(CheckRow {
                status: CheckStatus::Pass,
                name: format!("basecamp profile {profile}"),
                detail: format!("seeded at {}", profile_dir.display()),
                remediation: None,
            });
        } else {
            rows.push(CheckRow {
                status: CheckStatus::Fail,
                name: format!("basecamp profile {profile}"),
                detail: format!("missing {}", profile_dir.display()),
                remediation: Some("run `logos-scaffold basecamp setup`".to_string()),
            });
        }
    }
    let alice_modules =
        profile_module_root(&profiles_root.join(BASECAMP_PROFILE_ALICE), basecamp_repo)
            .join(BASECAMP_BASE_DIR_MODULES);

    {
        let mut entries: Vec<(&String, &ModuleEntry)> = project.config.modules.iter().collect();
        entries.sort_by_key(|(_, e)| e.role == ModuleRole::Dependency);
        for (_name, entry) in entries {
            let label = match entry.role {
                ModuleRole::Project => "basecamp module",
                ModuleRole::Dependency => "basecamp dep",
            };
            let src = module_entry_to_source(&project.root, entry);
            rows.push(captured_source_row(label, &src, &alice_modules));
        }
    }

    {
        let basecamp_pin = basecamp_repo.map(|r| r.pin.as_str()).unwrap_or_default();
        let lgpm_pin = project
            .config
            .lgpm_repo
            .as_ref()
            .map(|r| r.pin.as_str())
            .unwrap_or_default();
        let default_lgpm = default_lgpm_repo(DEFAULT_LGPM_PIN);
        let lgpm_repo = project.config.lgpm_repo.as_ref().unwrap_or(&default_lgpm);
        let (status, detail, remediation) = basecamp_repo
            .and_then(|b| describe_retired_pins(b, lgpm_repo))
            .unwrap_or_else(|| describe_pin_set(basecamp_pin, lgpm_pin));
        rows.push(CheckRow {
            status,
            name: "basecamp pin set".to_string(),
            detail,
            remediation,
        });
    }

    // Dep-pin drift: captured `role = Dependency` entry rev differs from the
    // scaffold default for the same module_name. Exact-match lookup — no
    // repo-slug heuristic (R-I3 fix).
    for (name, default_ref) in BASECAMP_DEPENDENCIES {
        let Some(entry) = project.config.modules.get(*name) else {
            continue;
        };
        if entry.role != ModuleRole::Dependency {
            continue;
        }
        let captured_rev = github_flake_ref_rev(&entry.flake);
        let default_rev = github_flake_ref_rev(default_ref);
        let drifted = match (captured_rev, default_rev) {
            (Some(c), Some(d)) => c != d,
            _ => entry.flake.as_str() != *default_ref,
        };
        if drifted {
            rows.push(CheckRow {
                status: CheckStatus::Warn,
                name: format!("basecamp dep pin drift: {name}"),
                detail: format!(
                    "captured `{}` differs from scaffold default `{}`",
                    captured_rev.unwrap_or(&entry.flake),
                    default_rev.unwrap_or(default_ref),
                ),
                remediation: Some(
                    if RETIRED_DEPENDENCY_FLAKES
                        .iter()
                        .any(|(n, flake)| n == name && *flake == entry.flake)
                    {
                        "this is a retired scaffold default; run `logos-scaffold basecamp setup` \
                         to move it to the current one."
                            .to_string()
                    } else {
                        format!(
                            "module may not work against a basecamp release built with the \
                             scaffold default. Update `[modules.{name}].flake` in scaffold.toml \
                             to a compatible rev."
                        )
                    },
                ),
            });
        }
    }

    if let Some(expected) = platform_variant_key(basecamp_repo) {
        for profile in [BASECAMP_PROFILE_ALICE, BASECAMP_PROFILE_BOB] {
            let profile_dir = profiles_root.join(profile);
            if !profile_dir.is_dir() {
                continue;
            }
            for issue in check_manifest_variants(&profile_dir, profile, expected, basecamp_repo) {
                rows.push(CheckRow {
                    status: CheckStatus::Warn,
                    name: format!(
                        "basecamp variant: {} in profile {}",
                        issue.module_name, issue.profile
                    ),
                    detail: format!(
                        "main=[{}] missing expected `{}`; basecamp won't load this plugin",
                        issue.available_variants.join(","),
                        expected
                    ),
                    remediation: Some(format!(
                        "rebuild `{}` so its manifest.json `main.{}` key is populated \
                         (upstream logos-module-builder issue); then re-run `basecamp install`",
                        issue.module_name, expected
                    )),
                });
            }
        }
    }

    if let Ok(drift) = compute_module_drift(project) {
        for src in &drift.discovered_not_captured {
            rows.push(CheckRow {
                status: CheckStatus::Warn,
                name: "basecamp drift: uncaptured".to_string(),
                detail: format!(
                    "discovered `{}` but not captured in basecamp.state",
                    flake_ref(src)
                ),
                remediation: Some(
                    "run `logos-scaffold basecamp modules` to refresh capture".to_string(),
                ),
            });
        }
    }
}

/// Report on the `[repos.basecamp]` / `[repos.lgpm]` pin pair.
///
/// The two are one decision, not two: basecamp embeds the same
/// `logos-package-manager` library that the `lgpm` CLI is built from, so
/// scaffold's default `lgpm` pin is whatever rev the default basecamp pin
/// locks (see ADR "Basecamp Pin Bumps Move as a Set"). That makes exactly one
/// state worth warning about — a project that moved one pin and left the other
/// where it was, which is how an installer and an app end up disagreeing about
/// package format with no error at install time.
///
/// Retired default pins are reported separately, by [`describe_retired_pins`],
/// which takes precedence over this row.
///
/// Deliberately *not* a warning: a project pinned away from both defaults to a
/// rev scaffold never shipped (a fork, a release scaffold has not caught up
/// with yet). Warning on it every run would train people to ignore the row
/// that matters. It still gets a line naming the supported release, so which
/// pins are in play is visible in the report.
fn describe_pin_set(
    basecamp_pin: &str,
    lgpm_pin: &str,
) -> (crate::model::CheckStatus, String, Option<String>) {
    use crate::model::CheckStatus;

    // An empty pin is not a third state: `setup` fills an unset or blank pin
    // with the scaffold default (see `cmd_basecamp_setup`), so the *effective*
    // pin of a project missing `[repos.lgpm]` is `DEFAULT_LGPM_PIN`. Reading
    // blank as "not at the default" would warn about a split pair on a project
    // whose two effective pins are exactly the matched defaults — the row is
    // meant to catch a half-finished bump, not a section a user never wrote.
    let basecamp_default = basecamp_pin.is_empty() || basecamp_pin == DEFAULT_BASECAMP_PIN;
    let lgpm_default = lgpm_pin.is_empty() || lgpm_pin == DEFAULT_LGPM_PIN;
    let short = |pin: &str| -> String {
        if pin.is_empty() {
            "(unset)".to_string()
        } else {
            pin.chars().take(12).collect()
        }
    };
    let summary = format!(
        "basecamp {} / lgpm {}",
        short(basecamp_pin),
        short(lgpm_pin)
    );

    match (basecamp_default, lgpm_default) {
        (true, true) => (
            CheckStatus::Pass,
            format!("{summary} — scaffold defaults"),
            None,
        ),
        (false, false) => (
            CheckStatus::Pass,
            format!(
                "{summary} — both pinned away from the scaffold defaults (scaffold supports \
                 basecamp {DEFAULT_BASECAMP_RELEASE})"
            ),
            None,
        ),
        (matched_basecamp, _) => {
            let (moved, stale) = if matched_basecamp {
                ("basecamp", "lgpm")
            } else {
                ("lgpm", "basecamp")
            };
            (
                CheckStatus::Warn,
                format!(
                    "{summary} — {moved} is at the scaffold default but {stale} is not; the two \
                     pins are read as one set"
                ),
                Some(format!(
                    "basecamp embeds the same package-manager library `lgpm` is built from, so a \
                     split pair can install modules the app then cannot read. Set both \
                     `[repos.basecamp].pin` and `[repos.lgpm].pin` to one release's set (the \
                     scaffold defaults are `{DEFAULT_BASECAMP_PIN}` and `{DEFAULT_LGPM_PIN}`), \
                     then re-run `logos-scaffold basecamp setup`."
                )),
            )
        }
    }
}

/// Doctor row for a project still on scaffold's retired default pins, or
/// `None` when it is not. Scaffold supports only the current basecamp release,
/// so this is a warning either way; the remediation depends on whether
/// `basecamp setup` can move the pair on its own.
fn describe_retired_pins(
    basecamp_repo: &RepoRef,
    lgpm_repo: &RepoRef,
) -> Option<(crate::model::CheckStatus, String, Option<String>)> {
    use crate::model::CheckStatus;
    let summary = format!(
        "basecamp {} / lgpm {}",
        basecamp_repo.pin.chars().take(12).collect::<String>(),
        lgpm_repo.pin.chars().take(12).collect::<String>()
    );
    match retired_pin_status(basecamp_repo, lgpm_repo) {
        RetiredPins::None => None,
        RetiredPins::Upgradable(label) => Some((
            CheckStatus::Warn,
            format!(
                "{summary} — basecamp {label}, a retired scaffold default; scaffold supports \
                 basecamp {DEFAULT_BASECAMP_RELEASE} only"
            ),
            Some(
                "run `logos-scaffold basecamp setup`: it moves a project on a retired default \
                 pin set to the current one (and rewrites captured default dependency pins), \
                 then rebuilds."
                    .to_string(),
            ),
        )),
        RetiredPins::Stuck(label) => Some((
            CheckStatus::Warn,
            format!(
                "{summary} — basecamp {label}, a retired scaffold default, with `lgpm` pinned \
                 elsewhere; scaffold supports basecamp {DEFAULT_BASECAMP_RELEASE} only"
            ),
            Some(format!(
                "`basecamp setup` will not move one half of a pair it did not write. Set \
                 `[repos.basecamp].pin` to `{DEFAULT_BASECAMP_PIN}` and `[repos.lgpm].pin` to \
                 `{DEFAULT_LGPM_PIN}`, then re-run `logos-scaffold basecamp setup`."
            )),
        )),
    }
}

/// One doctor row per captured source. Shows the flake ref verbatim plus a
/// tag/commit annotation for github refs and any `*.h` / `*.hpp` headers
/// already installed under alice's profile.
fn captured_source_row(
    label: &str,
    src: &BasecampSource,
    alice_modules: &Path,
) -> crate::model::CheckRow {
    use crate::model::{CheckRow, CheckStatus};
    let ref_text = flake_ref(src);
    let mut detail = ref_text.clone();

    if let BasecampSource::Flake(flake_ref) = src {
        if let Some(label) = github_ref_part_label(flake_ref) {
            detail.push_str(&format!("  ({label})"));
        }
        if let Some(module_name) = infer_module_name_from_flake_ref(flake_ref) {
            let headers = collect_api_headers(alice_modules, &module_name);
            if !headers.is_empty() {
                detail.push_str(&format!(
                    "\n    api headers: {}",
                    headers
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }

    CheckRow {
        status: CheckStatus::Pass,
        name: label.to_string(),
        detail,
        remediation: None,
    }
}

fn github_ref_part_label(flake_ref: &str) -> Option<String> {
    let rest = flake_ref.strip_prefix("github:")?;
    let before_frag = rest.split_once('#').map_or(rest, |(b, _)| b);
    let parts: Vec<&str> = before_frag.split('/').collect();
    if parts.len() < 3 {
        return None;
    }
    let ref_part = parts[2];
    let looks_like_commit = ref_part.len() >= 7
        && ref_part.len() <= 40
        && ref_part.chars().all(|c| c.is_ascii_hexdigit());
    if looks_like_commit {
        Some(format!("commit {}", &ref_part[..ref_part.len().min(12)]))
    } else {
        Some(format!("tag {ref_part}"))
    }
}

fn infer_module_name_from_flake_ref(flake_ref: &str) -> Option<String> {
    let before_frag = flake_ref.split_once('#').map_or(flake_ref, |(b, _)| b);
    if let Some(rest) = before_frag.strip_prefix("github:") {
        let repo = rest.split('/').nth(1)?;
        let trimmed = repo.trim_start_matches("logos-");
        return Some(trimmed.replace('-', "_"));
    }
    if let Some(rest) = before_frag.strip_prefix("path:") {
        return Some(
            Path::new(rest)
                .file_name()?
                .to_string_lossy()
                .replace('-', "_"),
        );
    }
    None
}

fn collect_api_headers(alice_modules: &Path, module_name: &str) -> Vec<PathBuf> {
    let module_dir = alice_modules.join(module_name);
    if !module_dir.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let candidates = [
        module_dir.clone(),
        module_dir.join("include"),
        module_dir.join("interfaces"),
    ];
    for dir in candidates {
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
                        if ext.eq_ignore_ascii_case("h") || ext.eq_ignore_ascii_case("hpp") {
                            out.push(path);
                        }
                    }
                }
            }
        }
    }
    out.sort();
    out
}

/// Probes a flake ref for the set of package names it exposes under the current
/// system. Returned list is used to detect `.#lgx` / `.#lgx-portable` in source
/// resolution.
///
/// `overrides` is the list of `(input_name, flake_ref)` pairs to pass as
/// `--override-input` to `nix eval`. Sub-flakes that declare inputs of the form
/// `path:../<sibling>` cannot be evaluated in pure mode without those overrides
/// — nix copies the flake into the store before evaluating, and `..` then
/// resolves under `/nix/store/` rather than the real project tree. Mirrors the
/// sibling-override plumbing already applied at build time.
trait LgxFlakeProbe {
    fn requires_nix(&self) -> bool {
        true
    }

    fn package_names(
        &self,
        flake_ref: &str,
        overrides: &[(String, String)],
    ) -> DynResult<Vec<String>>;
}

/// Auto-discover the project's own `.lgx` flakes, skipping scaffold's
/// directories and the project-local cache root.
fn discover_project_sources(
    project: &Project,
    probe: &dyn LgxFlakeProbe,
) -> DynResult<Vec<BasecampSource>> {
    let mut skip_subdirs: Vec<&str> = BASECAMP_AUTODISCOVER_SKIP_SUBDIRS.to_vec();
    let cache_root_first = first_path_component(&project.config.cache_root);
    if let Some(c) = cache_root_first.as_deref() {
        if !skip_subdirs.contains(&c) {
            skip_subdirs.push(c);
        }
    }
    resolve_install_sources(&project.root, probe, &skip_subdirs, "lgx", "lgx-portable")
}

/// Resolves the set of `.lgx` sources to install from explicit args and project auto-discovery.
///
/// Precedence:
/// 1. Explicit `--path` / `--flake` — wins if supplied.
/// 2. Project root `flake.nix` exposing `packages.<system>.<attr>` — build that attribute.
/// 3. Sub-directories with a `flake.nix` exposing the same.
/// 4. Project exposes only `.#<alt_attr>` — fail with a targeted hint pointing at it.
/// 5. No matching sources found anywhere — fail with a generic hint.
///
/// `attr` selects which flake output to target (`"lgx"` for `install`, `"lgx-portable"`
/// for `build-portable`). `alt_attr` is the variant reported in the fail-hint when only
/// the other one is present.
fn resolve_install_sources(
    project_root: &Path,
    probe: &dyn LgxFlakeProbe,
    skip_subdirs: &[&str],
    attr: &str,
    alt_attr: &str,
) -> DynResult<Vec<BasecampSource>> {
    let mut found = Vec::new();
    let mut alt_only_dirs = Vec::new();
    let root_flake = project_root.join("flake.nix");
    if root_flake.is_file() {
        // Root flake: no sibling overrides. The root's `path:./sub` inputs
        // stay inside the store copy; sibling-of-parent resolution doesn't
        // apply at this level.
        classify_flake_dir(
            project_root,
            probe,
            attr,
            alt_attr,
            &[],
            &mut found,
            &mut alt_only_dirs,
        )?;
    }

    if found.is_empty() {
        // Collect every flake-bearing sub-directory first so each probe call
        // knows its filesystem siblings (the other sub-flakes). Probing
        // `sub-a/flake.nix` with an input like `path:../sub-b` needs
        // `--override-input sub-b path:<abs>/sub-b`, otherwise nix copies
        // sub-a into the store and `..` resolves outside the store copy —
        // pure-eval rejects it.
        let mut sub_dirs: Vec<PathBuf> = Vec::new();
        for entry in fs::read_dir(project_root)
            .with_context(|| format!("read {}", project_root.display()))?
        {
            let entry =
                entry.with_context(|| format!("read entry in {}", project_root.display()))?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.starts_with('.') || skip_subdirs.iter().any(|s| *s == name) {
                continue;
            }
            if path.join("flake.nix").is_file() {
                sub_dirs.push(path);
            }
        }
        sub_dirs.sort();

        for dir in &sub_dirs {
            let siblings: Vec<&Path> = sub_dirs
                .iter()
                .filter(|&d| d != dir)
                .map(|p| p.as_path())
                .collect();
            classify_flake_dir(
                dir,
                probe,
                attr,
                alt_attr,
                &siblings,
                &mut found,
                &mut alt_only_dirs,
            )?;
        }
    }

    if !found.is_empty() {
        found.sort_by_key(flake_ref);
        return Ok(found);
    }

    if !alt_only_dirs.is_empty() {
        alt_only_dirs.sort();
        bail!(
            "found `.#{alt_attr}` in {dirs} but no `.#{attr}` output.\n\
             Next step: expose `packages.<system>.{attr}` in your flake, or re-run with \
             `--flake <path>#{alt_attr}` to opt into the {alt_attr} variant explicitly.\n\
             {COMPAT_DOCS_BREADCRUMB}",
            dirs = alt_only_dirs.join(", "),
        );
    }

    bail!(
        "no `.lgx` sources found in this project.\n\
         Next step: expose `packages.<system>.{attr}` in a `flake.nix` at the project root \
         (or in a sub-directory), or pass `--path <file.lgx>` / `--flake <ref>#{attr}`.\n\
         {COMPAT_DOCS_BREADCRUMB}"
    )
}

fn classify_flake_dir(
    dir: &Path,
    probe: &dyn LgxFlakeProbe,
    attr: &str,
    alt_attr: &str,
    siblings: &[&Path],
    found: &mut Vec<BasecampSource>,
    alt_only_dirs: &mut Vec<String>,
) -> DynResult<()> {
    debug_assert_ne!(
        attr, alt_attr,
        "classify_flake_dir requires distinct attr / alt_attr — the `else if` \
         would be unreachable and alt-only detection silently broken"
    );
    let flake_ref = format!("path:{}", dir.display());
    let overrides = probe_sibling_overrides(dir, siblings);
    let names = probe.package_names(&flake_ref, &overrides)?;
    // A flake that exposes only `alt_attr` (not the requested `attr`) is a failure case
    // handled by the caller with a targeted hint.
    if names.iter().any(|n| n == attr) {
        found.push(BasecampSource::Flake(format!("{flake_ref}#{attr}")));
    } else if names.iter().any(|n| n == alt_attr) {
        alt_only_dirs.push(dir.display().to_string());
    }
    Ok(())
}

/// Build `--override-input <input_name> path:<abs-sibling>` pairs by reading
/// `<target_dir>/flake.nix` for `path:../<sibling>` inputs and matching each
/// URL target against the sibling directories on disk.
///
/// We can't key overrides by the sibling's directory name because the sub-
/// flake's declared input name can differ (e.g. input `tictactoe_solo_ai`
/// referencing dir `logos-tictactoe-solo-ai`). Passing the override under the
/// wrong key emits a nix warning ("input has an override for a non-existent
/// input") and silently falls through to the original `path:..` URL — which
/// then fails pure-eval. So we parse flake.nix for the input name.
///
/// Parsing is best-effort line-level regex-lite. Matches `<name>.url = "…"`
/// (with or without an `inputs.` prefix) and the value starting with
/// `path:../`. Nix syntax it won't catch (multi-line values, let-bindings,
/// `inputs = { x = { url = …; }; }` nested blocks written on separate lines
/// from `x`) falls through and the probe may still fail — but the common
/// declarative form works.
fn probe_sibling_overrides(target_dir: &Path, siblings: &[&Path]) -> Vec<(String, String)> {
    let flake_nix = target_dir.join("flake.nix");
    let Ok(text) = fs::read_to_string(&flake_nix) else {
        return Vec::new();
    };
    let parsed = parse_path_dotdot_inputs(&text);
    if parsed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (input_name, sibling_stem) in parsed {
        let Some(sibling_path) = siblings.iter().find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == sibling_stem)
        }) else {
            continue;
        };
        let abs = sibling_path
            .canonicalize()
            .unwrap_or_else(|_| sibling_path.to_path_buf());
        out.push((input_name, format!("path:{}", abs.display())));
    }
    out
}

/// Parse lines of the form `<name>.url = "path:../<sibling>"` out of a
/// flake.nix text. Returns `(input_name, sibling_dir_stem)` pairs.
///
/// Deliberately permissive — matches both `inputs.foo.url = "…"` and bare
/// `foo.url = "…"` (the common form inside an `inputs = { … }` block).
/// The path: scheme must be present and start with `../`; anything else
/// (`github:`, `path:./sub`, absolute paths) is ignored as out-of-scope for
/// sibling-override resolution.
fn parse_path_dotdot_inputs(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some(url_at) = line.find(".url") else {
            continue;
        };
        let before_url = &line[..url_at];
        // Input name is the last identifier-ish token in `before_url`.
        let name = before_url
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .next()
            .unwrap_or("");
        if name.is_empty() || name == "inputs" {
            continue;
        }
        let after_url = &line[url_at + ".url".len()..];
        let Some(eq_at) = after_url.find('=') else {
            continue;
        };
        let Some(value) = extract_first_string_literal(&after_url[eq_at + 1..]) else {
            continue;
        };
        let Some(rest) = value.strip_prefix("path:../") else {
            continue;
        };
        let sibling = rest.split(['/', '?', '#']).next().unwrap_or("");
        if sibling.is_empty() {
            continue;
        }
        out.push((name.to_string(), sibling.to_string()));
    }
    out
}

/// Extract the first double-quoted string literal from `s`. Returns the
/// string's inner contents (no surrounding quotes). Doesn't handle escaped
/// quotes — good enough for URL values, which don't carry `\"` in practice.
fn extract_first_string_literal(s: &str) -> Option<String> {
    let start = s.find('"')? + 1;
    let rest = &s[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

pub(crate) fn flake_ref(src: &BasecampSource) -> String {
    match src {
        BasecampSource::Path(p) => p.clone(),
        BasecampSource::Flake(f) => f.clone(),
    }
}

/// Recover a `BasecampSource` from a stored `ModuleEntry.flake` string. A
/// captured `--path <file.lgx>` was stored as its raw path with no `path:`
/// prefix; everything else came from `flake_ref` on a `BasecampSource::Flake`.
/// The `.lgx` suffix is the discriminator — path-sources are always `.lgx`
/// files by construction (the CLI validates this on capture).
///
/// Flake refs are run through `normalize_flake_ref` so relative `path:./sub`
/// values persisted in scaffold.toml are re-anchored to `project_root` before
/// downstream consumers (nix build cwd, sibling override, metadata read) see
/// them.
fn module_entry_to_source(project_root: &Path, entry: &ModuleEntry) -> BasecampSource {
    if entry.flake.ends_with(".lgx") && !entry.flake.contains('#') {
        BasecampSource::Path(entry.flake.clone())
    } else {
        BasecampSource::Flake(normalize_flake_ref(project_root, &entry.flake))
    }
}

/// Convert captured modules in `[modules]` filtered by `role` into
/// a `Vec<BasecampSource>` in key order. Key order is BTreeMap-sorted, which
/// happens to give deps-first semantics only by coincidence — callers that
/// need deps-first explicitly should iterate by role.
fn project_role_sources(project: &Project, role: ModuleRole) -> Vec<BasecampSource> {
    project
        .config
        .modules
        .values()
        .filter(|e| e.role == role)
        .map(|e| module_entry_to_source(&project.root, e))
        .collect()
}

/// Return all captured sources with `role = Dependency` first, then
/// `role = Project`. Install's existing invariant is "deps before project
/// sources" so a broken companion pin fails fast before any project build.
fn captured_sources_deps_first(project: &Project) -> Vec<BasecampSource> {
    let mut deps = project_role_sources(project, ModuleRole::Dependency);
    deps.extend(project_role_sources(project, ModuleRole::Project));
    deps
}

fn total_captured_modules(project: &Project) -> usize {
    project.config.modules.len()
}

/// Create XDG-rooted profile dirs under `profiles_root` for every named profile.
/// Returns the list of profile names that now exist (idempotent).
fn seed_profiles(
    profiles_root: &Path,
    names: &[&str],
    basecamp_repo: Option<&RepoRef>,
) -> DynResult<Vec<String>> {
    let subpath = basecamp_xdg_subpath(basecamp_repo);
    let mut seeded = Vec::new();
    for name in names {
        let profile_dir = profiles_root.join(name);
        for xdg in ["xdg-config", "xdg-data", "xdg-cache"] {
            let path = profile_dir.join(xdg).join(subpath);
            fs::create_dir_all(&path)
                .with_context(|| format!("create profile dir {}", path.display()))?;
        }
        let home = profile_dir.join(PROFILE_HOME_DIR);
        fs::create_dir_all(&home)
            .with_context(|| format!("create profile dir {}", home.display()))?;
        // Per-profile temp root for the launch-time `TMPDIR` export (#89).
        // Flat — no BASECAMP_XDG_APP_SUBPATH suffix: Qt's
        // `QLocalServer::listen("logos_token_…")` writes a socket file
        // directly under the temp root.
        let tmp_dir = profile_dir.join("xdg-tmp");
        fs::create_dir_all(&tmp_dir)
            .with_context(|| format!("create profile dir {}", tmp_dir.display()))?;
        seeded.push(name.to_string());
    }
    Ok(seeded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use tempfile::tempdir;

    struct FakeProbe {
        answers: RefCell<HashMap<String, Vec<String>>>,
    }

    impl FakeProbe {
        fn new(answers: &[(&str, &[&str])]) -> Self {
            let mut map = HashMap::new();
            for (k, v) in answers {
                map.insert(k.to_string(), v.iter().map(|s| s.to_string()).collect());
            }
            Self {
                answers: RefCell::new(map),
            }
        }
    }

    impl LgxFlakeProbe for FakeProbe {
        fn requires_nix(&self) -> bool {
            false
        }

        fn package_names(
            &self,
            flake_ref: &str,
            _overrides: &[(String, String)],
        ) -> DynResult<Vec<String>> {
            Ok(self
                .answers
                .borrow()
                .get(flake_ref)
                .cloned()
                .unwrap_or_default())
        }
    }

    #[test]
    fn resolve_install_sources_uses_root_flake_lgx() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        fs::write(root.join("flake.nix"), b"{}").unwrap();
        let root_ref = format!("path:{}", root.display());
        let probe = FakeProbe::new(&[(root_ref.as_str(), &["lgx", "default"])]);
        let got =
            resolve_install_sources(root, &probe, &[], "lgx", "lgx-portable").expect("resolve");
        assert_eq!(got, vec![BasecampSource::Flake(format!("{root_ref}#lgx"))]);
    }

    #[test]
    fn resolve_install_sources_selects_portable_when_attr_is_lgx_portable() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        fs::write(root.join("flake.nix"), b"{}").unwrap();
        let root_ref = format!("path:{}", root.display());
        let probe = FakeProbe::new(&[(root_ref.as_str(), &["lgx", "lgx-portable"])]);
        let got =
            resolve_install_sources(root, &probe, &[], "lgx-portable", "lgx").expect("resolve");
        assert_eq!(
            got,
            vec![BasecampSource::Flake(format!("{root_ref}#lgx-portable"))],
            "when requesting lgx-portable, the portable attr must win even if lgx is also present"
        );
    }

    #[test]
    fn resolve_install_sources_fails_when_requested_attr_absent() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        fs::write(root.join("flake.nix"), b"{}").unwrap();
        let root_ref = format!("path:{}", root.display());
        let probe = FakeProbe::new(&[(root_ref.as_str(), &["lgx"])]);
        let err = resolve_install_sources(root, &probe, &[], "lgx-portable", "lgx").unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("lgx-portable") && msg.contains("lgx") && msg.contains("--flake"),
            "expected alt-only hint for requested lgx-portable, got: {msg}"
        );
    }

    #[test]
    fn resolve_install_sources_discovers_subflakes_when_root_missing_lgx() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let sub_a = root.join("tictactoe");
        let sub_b = root.join("tictactoe-ui");
        let hidden = root.join(".not-a-sub");
        for d in [&sub_a, &sub_b, &hidden] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("flake.nix"), b"{}").unwrap();
        }
        let refs = [
            (format!("path:{}", sub_a.display()), vec!["lgx"]),
            (format!("path:{}", sub_b.display()), vec!["lgx"]),
            (format!("path:{}", hidden.display()), vec!["lgx"]),
        ];
        let answers: Vec<(&str, &[&str])> = refs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect();
        let probe = FakeProbe::new(&answers);
        let got =
            resolve_install_sources(root, &probe, &[], "lgx", "lgx-portable").expect("resolve");
        assert_eq!(
            got,
            vec![
                BasecampSource::Flake(format!("path:{}#lgx", sub_a.display())),
                BasecampSource::Flake(format!("path:{}#lgx", sub_b.display())),
            ],
            "hidden dotdirs must be skipped; results must be sorted"
        );
    }

    #[test]
    fn resolve_install_sources_portable_only_fails_with_hint() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        fs::write(root.join("flake.nix"), b"{}").unwrap();
        let root_ref = format!("path:{}", root.display());
        let probe = FakeProbe::new(&[(root_ref.as_str(), &["lgx-portable"])]);
        let err = resolve_install_sources(root, &probe, &[], "lgx", "lgx-portable").unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("lgx-portable") && msg.contains("--flake"),
            "expected portable-only hint, got: {msg}"
        );
    }

    #[test]
    fn resolve_install_sources_skips_named_subdirs() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        for name in ["target", "cache"] {
            let d = root.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("flake.nix"), b"{}").unwrap();
        }
        let real = root.join("real-mod");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("flake.nix"), b"{}").unwrap();
        let answers_owned = [
            (
                format!("path:{}", root.join("target").display()),
                vec!["lgx"],
            ),
            (
                format!("path:{}", root.join("cache").display()),
                vec!["lgx"],
            ),
            (format!("path:{}", real.display()), vec!["lgx"]),
        ];
        let answers: Vec<(&str, &[&str])> = answers_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect();
        let probe = FakeProbe::new(&answers);
        let got =
            resolve_install_sources(root, &probe, &["target", "cache"], "lgx", "lgx-portable")
                .expect("resolve");
        assert_eq!(
            got,
            vec![BasecampSource::Flake(format!(
                "path:{}#lgx",
                real.display()
            ))],
            "skip_subdirs must prune target/cache even if they contain flake.nix"
        );
    }

    #[test]
    fn resolve_install_sources_no_lgx_anywhere_fails_with_generic_hint() {
        let tmp = tempdir().expect("tempdir");
        let probe = FakeProbe::new(&[]);
        let err =
            resolve_install_sources(tmp.path(), &probe, &[], "lgx", "lgx-portable").unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("--path") && msg.contains("--flake"),
            "expected generic hint, got: {msg}"
        );
    }

    fn lgpm_failure(stderr: &str) -> anyhow::Error {
        crate::error::CommandFailed {
            command: "lgpm install".to_string(),
            label: "lgpm install".to_string(),
            exit_code: Some(1),
            stdout: String::new(),
            stderr: stderr.to_string(),
            log_path: None,
            message: "lgpm install failed".to_string(),
        }
        .into()
    }

    /// The pinned `lgpm` validates package structure and Merkle content hashes
    /// on install under every signature policy.
    /// A `.lgx` from pre-0.2 module tooling has no hashes at all, and upstream's
    /// message names neither the cause nor the fix, so scaffold has to.
    #[test]
    fn lgpm_install_hint_explains_a_package_missing_content_hashes() {
        let err = lgpm_failure("Package validation failed: Missing content hashes in manifest");
        let hint = lgpm_install_hint(&err).expect("hash failures must carry a hint");
        assert!(
            hint.contains("logos-module-builder") && hint.contains("nix-bundle-lgx"),
            "hint must name the rebuild path, got: {hint}"
        );
        assert!(
            hint.contains("[repos.lgpm].pin"),
            "hint must close off the wrong fix (downgrading lgpm), got: {hint}"
        );
    }

    /// The reverse skew of the hash case: an `lgpm` older than basecamp 0.3.0's
    /// rejects the `assets/` root entry (package icons) newer module tooling
    /// writes. The fix is the pin set, not the package.
    #[test]
    fn lgpm_install_hint_explains_a_package_newer_than_the_installer() {
        let err = lgpm_failure("Error: Package validation failed: Forbidden root entry: assets");
        let hint = lgpm_install_hint(&err).expect("forbidden root entries must carry a hint");
        assert!(
            hint.contains("basecamp doctor") && hint.contains("[repos.lgpm]"),
            "hint must point at the pin set, got: {hint}"
        );
    }

    #[test]
    fn upgrade_retired_pins_moves_exact_retired_defaults_only() {
        for (label, basecamp_pin, lgpm_pin) in RETIRED_BASECAMP_PIN_SETS {
            let mut basecamp = default_basecamp_repo(basecamp_pin);
            let mut lgpm = default_lgpm_repo(lgpm_pin);
            let mut modules = BTreeMap::new();
            modules.insert(
                "delivery_module".to_string(),
                ModuleEntry {
                    flake: RETIRED_DEPENDENCY_FLAKES[0].1.to_string(),
                    role: ModuleRole::Dependency,
                    standalone_app: None,
                },
            );
            modules.insert(
                "mymod".to_string(),
                ModuleEntry {
                    flake: RETIRED_DEPENDENCY_FLAKES[0].1.to_string(),
                    role: ModuleRole::Project,
                    standalone_app: None,
                },
            );
            let moved = upgrade_retired_pins(&mut basecamp, &mut lgpm, &mut modules);
            assert_eq!(basecamp.pin, DEFAULT_BASECAMP_PIN, "{label}");
            assert_eq!(lgpm.pin, DEFAULT_LGPM_PIN, "{label}");
            assert_eq!(
                modules["delivery_module"].flake, BASECAMP_DEPENDENCIES[0].1,
                "{label}: a captured retired default dependency must move"
            );
            assert_eq!(
                modules["mymod"].flake, RETIRED_DEPENDENCY_FLAKES[0].1,
                "{label}: project sources are the user's, never rewritten"
            );
            assert_eq!(
                moved.len(),
                3,
                "{label}: one line per change, got {moved:?}"
            );
        }

        // A deliberate custom pin — or a retired rev from a fork — is left alone.
        let custom = "0123456789012345678901234567890123456789";
        let mut basecamp = default_basecamp_repo(custom);
        let mut lgpm = default_lgpm_repo(custom);
        let mut forked = default_basecamp_repo(RETIRED_BASECAMP_PIN_SETS[0].1);
        forked.source = "https://example.com/fork/logos-basecamp.git".to_string();
        let mut modules = BTreeMap::new();
        assert!(upgrade_retired_pins(&mut basecamp, &mut lgpm, &mut modules).is_empty());
        assert!(upgrade_retired_pins(&mut forked, &mut lgpm, &mut modules).is_empty());
        assert_eq!(basecamp.pin, custom);
        assert_eq!(forked.pin, RETIRED_BASECAMP_PIN_SETS[0].1);
    }

    #[test]
    fn describe_retired_pins_warns_and_names_the_right_fix() {
        use crate::model::CheckStatus;
        for (label, basecamp_pin, lgpm_pin) in RETIRED_BASECAMP_PIN_SETS {
            let (status, detail, remediation) = describe_retired_pins(
                &default_basecamp_repo(basecamp_pin),
                &default_lgpm_repo(lgpm_pin),
            )
            .expect("a retired default set must be reported");
            assert_eq!(status, CheckStatus::Warn, "{label}: {detail}");
            assert!(detail.contains("retired"), "got: {detail}");
            assert!(
                remediation.is_some_and(|r| r.contains("basecamp setup")),
                "remediation must name the command that upgrades"
            );
        }

        // Retired basecamp with a hand-picked lgpm: setup will not move it, so
        // the remediation must not promise that it will.
        let custom = "0123456789012345678901234567890123456789";
        let (_, detail, remediation) = describe_retired_pins(
            &default_basecamp_repo(RETIRED_BASECAMP_PIN_SETS[0].1),
            &default_lgpm_repo(custom),
        )
        .expect("still reported");
        assert!(detail.contains("pinned elsewhere"), "got: {detail}");
        assert!(
            remediation.is_some_and(|r| r.contains(DEFAULT_BASECAMP_PIN)),
            "must spell out the pins to set by hand"
        );

        assert!(describe_retired_pins(
            &default_basecamp_repo(DEFAULT_BASECAMP_PIN),
            &default_lgpm_repo(DEFAULT_LGPM_PIN)
        )
        .is_none());
    }

    /// The pair only moves together: moving one half of a pair the user
    /// half-customised would manufacture exactly the split `doctor` warns
    /// about.
    #[test]
    fn upgrade_retired_pins_never_splits_a_pair() {
        let custom = "0123456789012345678901234567890123456789";
        let (_, retired_basecamp, retired_lgpm) = RETIRED_BASECAMP_PIN_SETS[0];
        let dep = || {
            let mut modules = BTreeMap::new();
            modules.insert(
                "delivery_module".to_string(),
                ModuleEntry {
                    flake: RETIRED_DEPENDENCY_FLAKES[0].1.to_string(),
                    role: ModuleRole::Dependency,
                    standalone_app: None,
                },
            );
            modules
        };

        // Retired basecamp + custom lgpm: nothing moves, not even the
        // companion flake (it is built for the current basecamp).
        let mut basecamp = default_basecamp_repo(retired_basecamp);
        let mut lgpm = default_lgpm_repo(custom);
        let mut modules = dep();
        assert!(upgrade_retired_pins(&mut basecamp, &mut lgpm, &mut modules).is_empty());
        assert_eq!(
            (basecamp.pin.as_str(), lgpm.pin.as_str()),
            (retired_basecamp, custom)
        );
        assert_eq!(
            modules["delivery_module"].flake,
            RETIRED_DEPENDENCY_FLAKES[0].1
        );

        // Custom basecamp + retired lgpm: nothing moves either.
        let mut basecamp = default_basecamp_repo(custom);
        let mut lgpm = default_lgpm_repo(retired_lgpm);
        assert!(upgrade_retired_pins(&mut basecamp, &mut lgpm, &mut dep()).is_empty());
        assert_eq!(lgpm.pin, retired_lgpm);

        // Current basecamp + retired lgpm (a half-finished manual bump): lgpm
        // catches up, which *closes* a split.
        let mut basecamp = default_basecamp_repo(DEFAULT_BASECAMP_PIN);
        let mut lgpm = default_lgpm_repo(retired_lgpm);
        let moved = upgrade_retired_pins(&mut basecamp, &mut lgpm, &mut BTreeMap::new());
        assert_eq!(lgpm.pin, DEFAULT_LGPM_PIN);
        assert_eq!(moved.len(), 1, "{moved:?}");

        // Retired basecamp + lgpm already current: basecamp catches up.
        let mut basecamp = default_basecamp_repo(retired_basecamp);
        let mut lgpm = default_lgpm_repo(DEFAULT_LGPM_PIN);
        upgrade_retired_pins(&mut basecamp, &mut lgpm, &mut BTreeMap::new());
        assert_eq!(basecamp.pin, DEFAULT_BASECAMP_PIN);
    }

    #[test]
    fn persist_retired_pin_upgrade_writes_scaffold_toml_before_announcing() {
        let tmp = tempdir().expect("tempdir");
        let mut project = seed_basecamp_project(tmp.path());
        let (_, retired_basecamp, retired_lgpm) = RETIRED_BASECAMP_PIN_SETS[0];
        let mut basecamp = default_basecamp_repo(retired_basecamp);
        let mut lgpm = default_lgpm_repo(retired_lgpm);
        let lines =
            persist_retired_pin_upgrade(&mut project, &mut basecamp, &mut lgpm).expect("persist");
        assert_eq!(lines.len(), 3, "{lines:?}");
        // The file on disk already carries the new pins — no build ran.
        let on_disk = load_project_at(tmp.path());
        assert_eq!(
            on_disk.config.basecamp_repo.unwrap().pin,
            DEFAULT_BASECAMP_PIN
        );
        assert_eq!(on_disk.config.lgpm_repo.unwrap().pin, DEFAULT_LGPM_PIN);

        // Nothing retired: nothing written, nothing announced.
        let before = fs::read_to_string(tmp.path().join("scaffold.toml")).unwrap();
        let lines =
            persist_retired_pin_upgrade(&mut project, &mut basecamp, &mut lgpm).expect("persist");
        assert!(lines.is_empty());
        assert_eq!(
            fs::read_to_string(tmp.path().join("scaffold.toml")).unwrap(),
            before
        );
    }

    /// `main_ui` (and the 0.1.x examples) have no flake to capture and no rev
    /// to pin, so the generic unresolved-dependency fixes would be dead ends.
    #[test]
    fn resolve_manifest_dependencies_names_the_fix_for_retired_bundled_modules() {
        let tmp = tempdir().expect("tempdir");
        seed_module_metadata(tmp.path(), "mymod", &["main_ui"]);
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let err = resolve_manifest_dependencies(&[src], &BTreeMap::new())
            .expect_err("a required retired module must fail capture")
            .to_string();
        assert!(
            err.contains("`main_ui`") && err.contains("metadata.json"),
            "{err}"
        );
        assert!(
            !err.contains("basecamp modules --flake"),
            "no dead-end fixes: {err}"
        );

        let tmp = tempdir().expect("tempdir");
        let metadata = serde_json::json!({
            "name": "mymod",
            "optional_dependencies": ["counter_qml"],
        });
        fs::write(tmp.path().join("metadata.json"), metadata.to_string()).unwrap();
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let added = resolve_manifest_dependencies(&[src], &BTreeMap::new())
            .expect("an optional retired module is skipped, not fatal");
        assert!(added.is_empty());
    }

    #[test]
    fn stale_setup_flags_binaries_built_for_another_pin() {
        let tmp = tempdir().expect("tempdir");
        let mut project = seed_basecamp_project(tmp.path());
        project.config.basecamp_repo = Some(default_basecamp_repo(DEFAULT_BASECAMP_PIN));
        let state = |pin: &str| BasecampState {
            pin: pin.to_string(),
            ..Default::default()
        };
        assert!(stale_setup(&project, &state(DEFAULT_BASECAMP_PIN)).is_none());
        assert!(
            stale_setup(&project, &state("")).is_none(),
            "pre-pin state files pass"
        );
        let (component, msg) = stale_setup(&project, &state(RETIRED_BASECAMP_PIN_SETS[0].1))
            .expect("a different pin is stale");
        assert_eq!(component, "basecamp");
        assert!(msg.contains("basecamp setup"), "got: {msg}");
    }

    #[test]
    fn stale_setup_flags_lgpm_built_for_another_pin() {
        let tmp = tempdir().expect("tempdir");
        let mut project = seed_basecamp_project(tmp.path());
        project.config.basecamp_repo = Some(default_basecamp_repo(DEFAULT_BASECAMP_PIN));
        project.config.lgpm_repo = Some(default_lgpm_repo(DEFAULT_LGPM_PIN));
        let state = |lgpm_pin: &str| BasecampState {
            pin: DEFAULT_BASECAMP_PIN.to_string(),
            lgpm_pin: lgpm_pin.to_string(),
            ..Default::default()
        };
        assert!(stale_setup(&project, &state(DEFAULT_LGPM_PIN)).is_none());
        assert!(
            stale_setup(&project, &state("")).is_none(),
            "state files without lgpm_pin pass"
        );
        let (component, msg) =
            stale_setup(&project, &state("2222222222222222222222222222222222222222"))
                .expect("an lgpm pin edit is stale");
        assert_eq!(component, "lgpm", "doctor names the row after lgpm");
        assert!(
            msg.starts_with("lgpm was set up for pin 2222"),
            "got: {msg}"
        );
        assert!(msg.contains(DEFAULT_LGPM_PIN), "got: {msg}");
    }

    #[test]
    fn entry_point_matches_attr_keeps_stacks_apart() {
        let dev = Path::new("/r/bin/LogosBasecamp");
        let appimage = Path::new("/r/logos-basecamp.AppImage");
        let mac = Path::new("/r/LogosBasecamp.app/Contents/MacOS/LogosBasecamp");
        assert!(entry_point_matches_attr(dev, "app"));
        assert!(entry_point_matches_attr(dev, "bin-bundle-dir"));
        assert!(!entry_point_matches_attr(appimage, "app"));
        assert!(entry_point_matches_attr(appimage, "bin-appimage"));
        assert!(!entry_point_matches_attr(dev, "bin-appimage"));
        assert!(entry_point_matches_attr(mac, "bin-macos-app"));
        assert!(!entry_point_matches_attr(mac, "app"));
    }

    #[test]
    fn build_basecamp_app_does_not_reuse_a_result_for_another_stack_or_a_dead_link() {
        let tmp = tempdir().expect("tempdir");
        let out_dir = tmp.path().join("pin");
        fs::create_dir_all(&out_dir).unwrap();
        // An AppImage result sitting at the dev attr's link name must not be
        // reused: the skip would launch a portable app as the dev stack.
        let appimage = tmp.path().join("appimage-output");
        touch_exe(&appimage, "logos-basecamp.AppImage");
        std::os::unix::fs::symlink(&appimage, out_dir.join("app-result")).unwrap();
        // A link whose store path was garbage-collected must not be reused.
        std::os::unix::fs::symlink(
            tmp.path().join("gone"),
            out_dir.join("bin-bundle-dir-result"),
        )
        .unwrap();
        for attr in ["app", "bin-bundle-dir"] {
            // Falls through to `nix build` in a repo dir that does not exist,
            // which fails — proving the skip did not fire.
            assert!(
                build_basecamp_app(
                    tmp.path(),
                    &tmp.path().join("missing"),
                    attr,
                    &out_dir,
                    true
                )
                .is_err(),
                "attr={attr} must not reuse the existing link"
            );
        }
    }

    #[test]
    fn basecamp_comm_candidates_map_an_appimage_onto_the_bundled_launcher() {
        let candidates = basecamp_comm_candidates("/r/logos-basecamp.AppImage");
        for expected in ["LogosBasecamp", ".LogosBasecamp", ".LogosBasecamp."] {
            assert!(
                candidates.iter().any(|c| c == expected),
                "{expected} missing from {candidates:?}"
            );
        }
    }

    #[test]
    fn build_basecamp_app_skips_nix_when_the_pinned_result_already_resolves() {
        let tmp = tempdir().expect("tempdir");
        let store = tmp.path().join("store-output");
        touch_exe(&store, "bin/LogosBasecamp");
        let out_dir = tmp.path().join("pin");
        fs::create_dir_all(&out_dir).unwrap();
        std::os::unix::fs::symlink(&store, out_dir.join("app-result")).unwrap();
        // No nix involved: the repo path does not even exist.
        let bin = build_basecamp_app(
            tmp.path(),
            &tmp.path().join("missing"),
            "app",
            &out_dir,
            true,
        )
        .expect("an existing result for an immutable pin must be reused");
        assert_eq!(bin, out_dir.join("app-result/bin/LogosBasecamp"));
    }

    #[test]
    fn pinned_basecamp_flake_follows_the_project_pin() {
        assert_eq!(
            pinned_basecamp_flake(None),
            format!("git+{BASECAMP_SOURCE}?rev={DEFAULT_BASECAMP_PIN}")
        );
        let mut repo = default_basecamp_repo("0.4.0-rc.3");
        assert_eq!(
            pinned_basecamp_flake(Some(&repo)),
            format!("git+{BASECAMP_SOURCE}?ref=0.4.0-rc.3")
        );
        repo.source = "github:someone/logos-basecamp".to_string();
        repo.pin = DEFAULT_BASECAMP_PIN.to_string();
        assert_eq!(
            pinned_basecamp_flake(Some(&repo)),
            format!("github:someone/logos-basecamp/{DEFAULT_BASECAMP_PIN}")
        );
        repo.source = String::new();
        repo.pin = String::new();
        assert_eq!(
            pinned_basecamp_flake(Some(&repo)),
            pinned_basecamp_flake(None),
            "blank fields fall back to the defaults, as in setup"
        );
    }

    #[test]
    fn is_commit_sha_accepts_only_full_hex_ids() {
        assert!(is_commit_sha(DEFAULT_BASECAMP_PIN));
        assert!(!is_commit_sha("0.3.0"));
        assert!(!is_commit_sha("master"));
        assert!(!is_commit_sha(&DEFAULT_BASECAMP_PIN[..12]));
    }

    #[test]
    fn count_installed_modules_ignores_lgpm_staging_dirs() {
        let tmp = tempdir().expect("tempdir");
        let profile_dir = tmp.path().join("alice");
        let modules = profile_module_root(&profile_dir, None).join(BASECAMP_BASE_DIR_MODULES);
        for dir in ["mymod", ".lgpm-staging-1234", ".lgpm-retired-5678"] {
            fs::create_dir_all(modules.join(dir)).unwrap();
        }
        assert_eq!(count_installed_modules(&profile_dir, None), 1);
    }

    /// The dev stack loads `<host>-dev` variants and the portable stack bare
    /// `<host>` ones; installing across that line fails at extraction.
    #[test]
    fn lgpm_install_hint_explains_a_dev_portable_variant_mismatch() {
        let err = lgpm_failure(
            "Package does not contain variant for platform: linux-amd64-dev \
             (package provides: linux-amd64)",
        );
        let hint = lgpm_install_hint(&err).expect("variant failures must carry a hint");
        assert!(
            hint.contains("#lgx-portable") && hint.contains("[repos.basecamp].attr"),
            "hint must name both sides of the mismatch, got: {hint}"
        );
    }

    /// Since basecamp 0.4.0's `lgpm`, a dev build that finds the portable
    /// variant replaces the `does not contain variant` error with its own
    /// wording (logos-basecamp#328). Both the new error and the stderr warning
    /// lgpm prints in every case must still reach the hint.
    #[test]
    fn lgpm_install_hint_explains_the_dev_build_wording() {
        for stderr in [
            "Error: This is a dev build, which installs only '-dev' variants; the package \
             has the portable variant 'linux-amd64'. Use a portable build: \
             https://github.com/logos-co/logos-basecamp/#portable-builds",
            "Warning: package '/x.lgx' has no variant matching this platform: tried \
             [linux-amd64-dev, linux-x86_64-dev], package provides [linux-amd64].",
        ] {
            let hint = lgpm_install_hint(&lgpm_failure(stderr))
                .unwrap_or_else(|| panic!("no hint for: {stderr}"));
            assert!(hint.contains("#lgx-portable"), "got: {hint}");
        }
    }

    /// The hash hint names a module-builder release in a `&'static str`; keep it
    /// in step with the constant the rest of scaffold quotes.
    #[test]
    fn lgpm_install_hint_names_the_current_module_builder_release() {
        let err = lgpm_failure("Package validation failed: Missing content hashes in manifest");
        let hint = lgpm_install_hint(&err).unwrap();
        assert!(
            hint.contains(&format!(
                "`logos-module-builder` {DEFAULT_MODULE_BUILDER_RELEASE}"
            )),
            "got: {hint}"
        );
    }

    /// Anything else must stay silent: a hint that fires on every failure
    /// teaches people to ignore hints, and lgpm's own stderr is already
    /// surfaced by `CommandFailed`.
    #[test]
    fn lgpm_install_hint_is_silent_on_unrecognised_failures() {
        assert!(lgpm_install_hint(&lgpm_failure("Permission denied")).is_none());
        assert!(lgpm_install_hint(&anyhow!("no such file or directory")).is_none());
    }

    /// `Package validation failed:` is liblgx's banner for every structural
    /// rejection, not a hash-specific signal — the pinned `lgpm` emits it
    /// verbatim for a malformed manifest too. Keying the hash hint on the
    /// banner told the author of a broken package to rebuild with newer
    /// tooling, which fixes nothing and buries the real message.
    #[test]
    fn lgpm_install_hint_does_not_blame_hashes_for_other_validation_failures() {
        // Both strings observed from the pinned lgpm rev against a real `.lgx`.
        let unrelated = lgpm_failure("Package validation failed: Manifest: 'name' field is empty");
        assert!(
            lgpm_install_hint(&unrelated).is_none(),
            "a non-hash validation failure must fall through to lgpm's own stderr"
        );

        let hashes = lgpm_failure("Package validation failed: Missing content hashes in manifest");
        assert!(
            lgpm_install_hint(&hashes).is_some_and(|h| h.contains("logos-module-builder")),
            "the hash failure must still be recognised"
        );
    }

    /// A split pin pair is the one state that silently breaks: the CLI writes
    /// packages in one library's format and the app reads them with another.
    #[test]
    fn describe_pin_set_warns_only_when_exactly_one_pin_is_at_the_default() {
        use crate::model::CheckStatus;

        let other = "0123456789012345678901234567890123456789";

        let (status, _, remediation) = describe_pin_set(DEFAULT_BASECAMP_PIN, DEFAULT_LGPM_PIN);
        assert_eq!(status, CheckStatus::Pass, "matching defaults must not warn");
        assert!(remediation.is_none());

        let (status, _, _) = describe_pin_set(other, other);
        assert_eq!(
            status,
            CheckStatus::Pass,
            "a deliberate joint pin away from the defaults is supported, not a warning"
        );

        for (basecamp, lgpm) in [(DEFAULT_BASECAMP_PIN, other), (other, DEFAULT_LGPM_PIN)] {
            let (status, detail, remediation) = describe_pin_set(basecamp, lgpm);
            assert_eq!(
                status,
                CheckStatus::Warn,
                "a split pair must warn (basecamp={basecamp}, lgpm={lgpm})"
            );
            assert!(
                detail.contains("one set"),
                "detail must say why it matters, got: {detail}"
            );
            assert!(
                remediation.is_some_and(|r| r.contains("basecamp setup")),
                "remediation must name the command that re-pins"
            );
        }
    }

    /// An unpinned project (no `[repos.*]` sections yet) reads as "at the
    /// defaults" rather than as a split pair — `setup` fills both in.
    #[test]
    fn describe_pin_set_does_not_warn_before_setup_has_filled_the_pins() {
        use crate::model::CheckStatus;
        let (status, detail, _) = describe_pin_set("", "");
        assert_eq!(status, CheckStatus::Pass);
        assert!(detail.contains("(unset)"), "got: {detail}");
    }

    /// One pin written and the other absent is the *same* pin set as both
    /// written, because `setup` resolves a blank pin to the scaffold default.
    /// Warning here sent a user to "fix" a split that does not exist — and the
    /// remediation told them to re-run `setup`, which would change nothing.
    #[test]
    fn describe_pin_set_treats_a_missing_section_as_the_default_not_a_split() {
        use crate::model::CheckStatus;

        for (basecamp, lgpm) in [(DEFAULT_BASECAMP_PIN, ""), ("", DEFAULT_LGPM_PIN)] {
            let (status, detail, remediation) = describe_pin_set(basecamp, lgpm);
            assert_eq!(
                status,
                CheckStatus::Pass,
                "an unwritten section is not a split pair (basecamp={basecamp:?}, lgpm={lgpm:?}), \
                 got: {detail}"
            );
            assert!(
                remediation.is_none(),
                "nothing to remediate: {remediation:?}"
            );
        }

        // ...but a pin explicitly moved to some *other* rev still warns: that
        // is the half-finished bump the row exists to catch.
        let other = "0123456789012345678901234567890123456789";
        let (status, _, _) = describe_pin_set(DEFAULT_BASECAMP_PIN, other);
        assert_eq!(status, CheckStatus::Warn, "a real split must still warn");
    }

    #[test]
    fn lgpm_install_args_pins_global_flags_before_subcommand() {
        let args = lgpm_install_args(
            Path::new("/p/modules"),
            Path::new("/p/plugins"),
            Path::new("/p/mod.lgx"),
        );
        let rendered: Vec<String> = args
            .iter()
            .map(|o| o.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                "--modules-dir",
                "/p/modules",
                "--ui-plugins-dir",
                "/p/plugins",
                "install",
                "--file",
                "/p/mod.lgx",
            ],
            "lgpm expects global --modules-dir / --ui-plugins-dir BEFORE the `install` subcommand"
        );
    }

    fn repo_with_attr(attr: &str) -> RepoRef {
        RepoRef {
            source: BASECAMP_SOURCE.to_string(),
            pin: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            build: RepoBuild::NixFlake,
            attr: attr.to_string(),
            attr_platform: std::collections::BTreeMap::new(),
            path: String::new(),
        }
    }

    #[test]
    fn is_portable_basecamp_picks_known_portable_attrs() {
        assert!(!is_portable_basecamp(None));
        assert!(!is_portable_basecamp(Some(&repo_with_attr(""))));
        assert!(!is_portable_basecamp(Some(&repo_with_attr("app"))));
        assert!(is_portable_basecamp(Some(&repo_with_attr("bin-macos-app"))));
        assert!(is_portable_basecamp(Some(&repo_with_attr("bin-appimage"))));
        assert!(is_portable_basecamp(Some(&repo_with_attr(
            "bin-bundle-dir"
        ))));
        assert!(!is_portable_basecamp(Some(&repo_with_attr("future-attr"))));
    }

    #[test]
    fn basecamp_xdg_subpath_switches_with_stack() {
        assert_eq!(basecamp_xdg_subpath(None), BASECAMP_XDG_APP_SUBPATH_DEV);
        assert_eq!(
            basecamp_xdg_subpath(Some(&repo_with_attr("app"))),
            BASECAMP_XDG_APP_SUBPATH_DEV
        );
        assert_eq!(
            basecamp_xdg_subpath(Some(&repo_with_attr("bin-macos-app"))),
            BASECAMP_XDG_APP_SUBPATH_PORTABLE
        );
    }

    #[test]
    fn set_module_root_env_defaults_to_profile_module_root_when_unset() {
        let portable = repo_with_attr("bin-macos-app");
        let project_root = Path::new("/abs/project");
        let profile_dir = project_root
            .join(".scaffold/basecamp/profiles")
            .join("alice");
        let mut env: BTreeMap<String, OsString> = BTreeMap::new();
        set_module_root_env(&mut env, project_root, &profile_dir, Some(&portable));
        let expected = profile_dir
            .join("xdg-data")
            .join(BASECAMP_XDG_APP_SUBPATH_PORTABLE);
        assert_eq!(env.get("LOGOS_USER_DIR").map(PathBuf::from), Some(expected));
    }

    /// Basecamp 0.1.x read `LOGOS_DATA_DIR`; scaffold supports only 0.4.0,
    /// which never reads it, so `launch` must not invent one.
    #[test]
    fn set_module_root_env_does_not_export_the_retired_data_dir_key() {
        let project_root = Path::new("/abs/project");
        let profile_dir = project_root.join("profiles/alice");
        for attr in ["app", "bin-macos-app", "bin-appimage", "bin-bundle-dir"] {
            let mut env: BTreeMap<String, OsString> = BTreeMap::new();
            set_module_root_env(
                &mut env,
                project_root,
                &profile_dir,
                Some(&repo_with_attr(attr)),
            );
            assert!(!env.contains_key("LOGOS_DATA_DIR"), "attr={attr}");
        }
    }

    #[test]
    fn set_module_root_env_absolutizes_relative_logos_user_dir() {
        let portable = repo_with_attr("bin-macos-app");
        let project_root = Path::new("/abs/project");
        let profile_dir = project_root.join("profiles/alice");
        let mut env: BTreeMap<String, OsString> = BTreeMap::new();
        // Basecamp consumes the LOGOS_USER_DIR env var verbatim (only the
        // --user-dir flag is absolutized app-side), so a relative value would
        // scatter state under the app's cwd.
        env.insert("LOGOS_USER_DIR".into(), OsString::from("custom/user"));
        set_module_root_env(&mut env, project_root, &profile_dir, Some(&portable));
        assert_eq!(
            env.get("LOGOS_USER_DIR").map(PathBuf::from),
            Some(project_root.join("custom/user"))
        );
    }

    #[test]
    fn set_module_root_env_leaves_absolute_caller_value_untouched() {
        let portable = repo_with_attr("bin-macos-app");
        let project_root = Path::new("/abs/project");
        let profile_dir = project_root.join("profiles/alice");
        let mut env: BTreeMap<String, OsString> = BTreeMap::new();
        env.insert("LOGOS_USER_DIR".into(), OsString::from("/another/place"));
        set_module_root_env(&mut env, project_root, &profile_dir, Some(&portable));
        assert_eq!(
            env.get("LOGOS_USER_DIR").map(PathBuf::from),
            Some(PathBuf::from("/another/place"))
        );
    }

    #[test]
    fn set_module_root_env_treats_empty_caller_value_as_unset() {
        let portable = repo_with_attr("bin-macos-app");
        let project_root = Path::new("/abs/project");
        let profile_dir = project_root.join("profiles/alice");
        let mut env: BTreeMap<String, OsString> = BTreeMap::new();
        // An empty value (e.g. `LOGOS_USER_DIR = ""` in [basecamp.env]) would
        // absolutize to the project root itself, which is not a module root;
        // it must fall back to the profile default instead.
        env.insert("LOGOS_USER_DIR".into(), OsString::from("  "));
        set_module_root_env(&mut env, project_root, &profile_dir, Some(&portable));
        let expected = profile_dir
            .join("xdg-data")
            .join(BASECAMP_XDG_APP_SUBPATH_PORTABLE);
        assert_eq!(env.get("LOGOS_USER_DIR").map(PathBuf::from), Some(expected));
    }

    /// `LOGOS_USER_DIR` is what makes per-profile isolation work on a host
    /// whose `QStandardPaths::AppDataLocation` ignores `XDG_DATA_HOME`
    /// (macOS). It therefore has to be written for every stack: without it
    /// `alice` and `bob` both load
    /// `~/Library/Application Support/Logos/LogosBasecamp[Dev]`.
    #[test]
    fn set_module_root_env_always_exports_user_dir_whatever_the_stack() {
        let project_root = Path::new("/abs/project");
        let profile_dir = project_root.join("profiles/alice");
        for attr in ["app", "bin-macos-app", "bin-appimage", ""] {
            let repo = repo_with_attr(attr);
            let mut env: BTreeMap<String, OsString> = BTreeMap::new();
            set_module_root_env(&mut env, project_root, &profile_dir, Some(&repo));
            let exported = env
                .get(BASECAMP_MODULE_ROOT_ENV_VAR_USER_DIR)
                .map(PathBuf::from)
                .unwrap_or_else(|| panic!("LOGOS_USER_DIR must be set (attr={attr})"));
            assert_eq!(
                exported,
                profile_module_root(&profile_dir, Some(&repo)),
                "LOGOS_USER_DIR must point at this profile's module root (attr={attr})"
            );
        }
    }

    /// Basecamp consumes `LOGOS_USER_DIR` as the *base* directory and appends
    /// `modules/` and `plugins/` to it — so the exported value has to sit at
    /// exactly the depth `basecamp install` writes into, not one level above
    /// or below it; otherwise the profile loads zero project modules while
    /// every other test stays green.
    ///
    /// Two independent things are pinned here, and they need different kinds of
    /// assertion because they are different kinds of contract:
    ///
    ///   * **Exporter vs. installer** — the exported value must be the parent of
    ///     the dirs `basecamp install` writes into. Both sides route through
    ///     `basecamp_xdg_subpath`, so this catches a depth change in
    ///     `set_module_root_env`'s join chain alone (either direction), which
    ///     is the drift scaffold can introduce on its own.
    ///   * **The shared value itself** — `Logos/LogosBasecamp` is basecamp's
    ///     `LogosBasecampPaths.h::baseDirectory()`, not something scaffold
    ///     chooses. Because the exported path is *derived from*
    ///     `BASECAMP_XDG_APP_SUBPATH_PORTABLE`, only a literal can pin it —
    ///     asserting against the constant co-moves with the edit it is meant to
    ///     catch and passes for `Logos/LogosBasecamp/WRONG_DEPTH`.
    #[test]
    fn set_module_root_env_defaults_to_the_dir_install_writes_into() {
        let portable = repo_with_attr("bin-macos-app");
        let project_root = Path::new("/abs/project");
        let profiles_root = project_root.join(BASECAMP_PROFILES_REL);
        let profile_dir = profiles_root.join(BASECAMP_PROFILE_ALICE);
        let mut env: BTreeMap<String, OsString> = BTreeMap::new();
        set_module_root_env(&mut env, project_root, &profile_dir, Some(&portable));

        let (modules_dir, plugins_dir) =
            profile_modules_and_plugins(&profiles_root, BASECAMP_PROFILE_ALICE, Some(&portable));
        let exported = env
            .get(BASECAMP_MODULE_ROOT_ENV_VAR_USER_DIR)
            .map(PathBuf::from)
            .expect("LOGOS_USER_DIR must be exported");
        assert_eq!(
            modules_dir.parent(),
            Some(exported.as_path()),
            "LOGOS_USER_DIR must be the parent of the modules dir install writes into"
        );
        assert_eq!(
            plugins_dir.parent(),
            Some(exported.as_path()),
            "LOGOS_USER_DIR must be the parent of the plugins dir install writes into"
        );
        // Literal, not `BASECAMP_XDG_APP_SUBPATH_PORTABLE`: `exported` is built
        // *from* that constant, so asserting against it would move in lockstep
        // with the value it is meant to pin.
        assert!(
            exported.ends_with("Logos/LogosBasecamp"),
            "LOGOS_USER_DIR must end in Logos/LogosBasecamp (basecamp's own \
             baseDirectory()); changing this is an upstream-contract change, got: {}",
            exported.display()
        );
    }

    #[test]
    fn absolutize_canonicalizes_relative_base() {
        // `.` always exists, so canonicalize resolves it against the test cwd
        // without the test itself having to change directories.
        let resolved = absolutize(Path::new("."), Path::new("custom/data"));
        assert!(resolved.is_absolute(), "got: {}", resolved.display());
        assert_eq!(
            resolved,
            std::env::current_dir()
                .expect("test cwd")
                .join("custom/data")
        );
    }

    #[test]
    fn platform_variant_key_returns_dev_or_bare_suffix_per_stack() {
        let dev = platform_variant_key(None).expect("dev variant key for current host");
        let portable = platform_variant_key(Some(&repo_with_attr("bin-macos-app")))
            .expect("portable variant key for current host");
        assert!(dev.ends_with("-dev"), "got: {dev}");
        assert!(!portable.ends_with("-dev"), "got: {portable}");
        assert_eq!(portable, dev.trim_end_matches("-dev"));
    }

    #[test]
    fn apply_module_attr_for_stack_is_noop_on_dev() {
        let input = vec![
            BasecampSource::Flake("path:/a#lgx".to_string()),
            BasecampSource::Flake("github:foo/bar/abc#lgx".to_string()),
            BasecampSource::Path("/p/m.lgx".to_string()),
        ];
        let got = apply_module_attr_for_stack(input.clone(), None);
        assert_eq!(got, input);
    }

    #[test]
    fn apply_module_attr_for_stack_rewrites_lgx_to_portable_for_portable_basecamp() {
        let portable = repo_with_attr("bin-macos-app");
        let input = vec![
            BasecampSource::Flake("path:/a#lgx".to_string()),
            BasecampSource::Flake("github:foo/bar/abc#lgx".to_string()),
            BasecampSource::Flake("path:/c#lgx-portable".to_string()),
            BasecampSource::Flake("path:/d#custom".to_string()),
            BasecampSource::Path("/p/m.lgx".to_string()),
        ];
        let got = apply_module_attr_for_stack(input, Some(&portable));
        assert_eq!(
            got,
            vec![
                BasecampSource::Flake("path:/a#lgx-portable".to_string()),
                BasecampSource::Flake("github:foo/bar/abc#lgx-portable".to_string()),
                BasecampSource::Flake("path:/c#lgx-portable".to_string()),
                BasecampSource::Flake("path:/d#custom".to_string()),
                BasecampSource::Path("/p/m.lgx".to_string()),
            ]
        );
    }

    #[test]
    fn seed_profiles_uses_portable_subpath_when_basecamp_is_portable() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path().join("profiles");
        let portable = repo_with_attr("bin-macos-app");
        seed_profiles(&root, &["alice"], Some(&portable)).expect("seed");
        for xdg in ["xdg-config", "xdg-data", "xdg-cache"] {
            assert!(root
                .join("alice")
                .join(xdg)
                .join(BASECAMP_XDG_APP_SUBPATH_PORTABLE)
                .is_dir());
            assert!(!root
                .join("alice")
                .join(xdg)
                .join(BASECAMP_XDG_APP_SUBPATH_DEV)
                .exists());
        }
    }

    #[test]
    fn sibling_overrides_pair_path_flakes_under_a_shared_parent() {
        // Set up a repo with three sub-flakes sharing a parent and two
        // distractors (different-parent flake, path source, remote flake).
        // Target is the ui-cpp flake; it declares `tictactoe` as an input
        // pointing at the sibling. Only that sibling should produce an
        // override; the others must be filtered out.
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let tictactoe = repo.join("tictactoe");
        let ui_cpp = repo.join("tictactoe-ui-cpp");
        fs::create_dir_all(&tictactoe).unwrap();
        fs::create_dir_all(&ui_cpp).unwrap();
        fs::write(
            ui_cpp.join("flake.nix"),
            r#"{ inputs.tictactoe.url = "path:../tictactoe"; outputs = {...}: {}; }"#,
        )
        .unwrap();

        let target = BasecampSource::Flake(format!("path:{}#lgx", ui_cpp.display()));
        let all = vec![
            BasecampSource::Flake(format!("path:{}#lgx", tictactoe.display())),
            BasecampSource::Flake(format!("path:{}#lgx", ui_cpp.display())),
            BasecampSource::Flake("path:/elsewhere/other#lgx".to_string()),
            BasecampSource::Path("/repo/prebuilt.lgx".to_string()),
            BasecampSource::Flake("github:foo/bar#lgx".to_string()),
        ];
        let got = sibling_overrides_for(&target, &all);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "tictactoe");
        assert!(got[0].1.starts_with("path:/"));
        assert!(got[0].1.ends_with("tictactoe"));
    }

    #[test]
    fn sibling_overrides_use_declared_input_name_not_dirname() {
        // Target's flake declares `inputs.core.url = "path:../core-src"` —
        // input name `core`, sibling directory `core-src`. Override must key
        // by `core`, not `core-src`.
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let core_src = repo.join("core-src");
        let ui = repo.join("ui");
        fs::create_dir_all(&core_src).unwrap();
        fs::create_dir_all(&ui).unwrap();
        fs::write(
            ui.join("flake.nix"),
            r#"{ inputs.core.url = "path:../core-src"; outputs = {...}: {}; }"#,
        )
        .unwrap();

        let target = BasecampSource::Flake(format!("path:{}#lgx", ui.display()));
        let all = vec![
            BasecampSource::Flake(format!("path:{}#lgx", core_src.display())),
            BasecampSource::Flake(format!("path:{}#lgx", ui.display())),
        ];
        let got = sibling_overrides_for(&target, &all);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "core", "override must key by declared input name");
        assert!(got[0].1.ends_with("core-src"));
    }

    #[test]
    fn retain_declared_overrides_drops_unknown_names() {
        let declared: std::collections::HashSet<String> =
            ["tictactoe".to_string()].into_iter().collect();
        let kept = retain_declared_overrides(
            vec![
                ("tictactoe".to_string(), "path:/a".to_string()),
                ("tictactoe-ui-cpp".to_string(), "path:/b".to_string()),
                ("tictactoe-ui-qml".to_string(), "path:/c".to_string()),
            ],
            &declared,
        );
        assert_eq!(kept, vec![("tictactoe".to_string(), "path:/a".to_string())]);
    }

    #[test]
    fn retain_declared_overrides_empty_declared_drops_all() {
        let declared = std::collections::HashSet::new();
        let kept =
            retain_declared_overrides(vec![("x".to_string(), "path:/x".to_string())], &declared);
        assert!(kept.is_empty());
    }

    #[test]
    fn sibling_overrides_returns_empty_for_path_sources_and_remote_flakes() {
        let all = vec![
            BasecampSource::Flake("path:/repo/a#lgx".to_string()),
            BasecampSource::Flake("path:/repo/b#lgx".to_string()),
        ];
        assert!(
            sibling_overrides_for(&BasecampSource::Path("/anywhere.lgx".to_string()), &all)
                .is_empty(),
            "Path sources don't need overrides — they aren't built with nix"
        );
        assert!(
            sibling_overrides_for(&BasecampSource::Flake("github:x/y#lgx".to_string()), &all)
                .is_empty(),
            "remote flakes don't get sibling-override treatment (no shared local parent)"
        );
    }

    #[test]
    fn flake_out_link_name_avoids_slug_collisions() {
        // Two refs that would slugify to the same base name must not produce the same
        // out-link file, or one `nix build` will silently clobber the other.
        let a = flake_out_link_name("github:logos-co/x#lgx");
        let b = flake_out_link_name("github_logos_co_x_lgx");
        assert_ne!(a, b);
        assert!(a.ends_with("-result") && b.ends_with("-result"));
    }

    #[test]
    fn seed_profiles_creates_xdg_subdirs_for_each_name() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path().join("profiles");

        let names = ["alice", "bob"];
        let seeded = seed_profiles(&root, &names, None).expect("seed");
        assert_eq!(seeded, vec!["alice".to_string(), "bob".to_string()]);

        for name in names {
            for xdg in ["xdg-config", "xdg-data", "xdg-cache"] {
                let dir = root.join(name).join(xdg).join(BASECAMP_XDG_APP_SUBPATH_DEV);
                assert!(dir.is_dir(), "expected XDG subdir at {}", dir.display());
            }
            // #89: per-profile temp root, created flat (no app subpath).
            let tmp = root.join(name).join("xdg-tmp");
            assert!(tmp.is_dir(), "expected temp dir at {}", tmp.display());
        }
    }

    #[test]
    fn launch_env_exports_xdg_under_profile_dir_and_profile_name() {
        let profile_dir = Path::new("/p/alice");
        let env = launch_env(profile_dir, "alice", Path::new("/tmp/lgs-t-alice"));
        assert_eq!(
            env.get("XDG_CONFIG_HOME").unwrap(),
            &OsString::from("/p/alice/xdg-config")
        );
        assert_eq!(
            env.get("XDG_DATA_HOME").unwrap(),
            &OsString::from("/p/alice/xdg-data")
        );
        assert_eq!(
            env.get("XDG_CACHE_HOME").unwrap(),
            &OsString::from("/p/alice/xdg-cache")
        );
        // Modules that ignore XDG (the storage module uses
        // `$HOME/.logos_storage`) must not share the caller's HOME.
        assert_eq!(env.get("HOME").unwrap(), &OsString::from("/p/alice/home"));
        // #89: per-profile TMPDIR prevents the cross-profile QLocalServer
        // socket-name collision that SIGSEGVs Qt RemoteObjects. It is the
        // resolved runtime dir, never a path inside the profile (and so never
        // inside the project) — see `resolve_profile_runtime_dir`.
        assert_eq!(
            env.get("TMPDIR").unwrap(),
            &OsString::from("/tmp/lgs-t-alice")
        );
        assert_eq!(env.get("LOGOS_PROFILE").unwrap(), &OsString::from("alice"));
    }

    #[test]
    fn launch_env_overrides_apply_append_then_global_then_profile() {
        let mut cfg = BasecampConfig::default();
        cfg.env.insert("QT_DEBUG_PLUGINS".into(), "1".into());
        cfg.env
            .insert("LOGOS_STORAGE_API_PORT".into(), "8080".into());
        cfg.env_append.insert(
            "QT_PLUGIN_PATH".into(),
            vec!["/nix/store/a/plugins".into(), "/nix/store/b/plugins".into()],
        );
        cfg.profiles.insert(
            "alice".into(),
            crate::model::BasecampProfile {
                env: [("LOGOS_STORAGE_API_PORT".to_string(), "8081".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );

        let mut env = launch_env(
            Path::new("/p/alice"),
            "alice",
            Path::new("/tmp/lgs-t-alice"),
        );
        apply_launch_env_overrides(&mut env, &cfg, "alice", &BTreeMap::new(), |k| {
            (k == "QT_PLUGIN_PATH").then(|| OsString::from("/usr/lib/qt/plugins"))
        });

        // append: inherited value prepended, configured paths ':'-joined.
        assert_eq!(
            env.get("QT_PLUGIN_PATH").unwrap(),
            &OsString::from("/usr/lib/qt/plugins:/nix/store/a/plugins:/nix/store/b/plugins")
        );
        // global plain env.
        assert_eq!(env.get("QT_DEBUG_PLUGINS").unwrap(), &OsString::from("1"));
        // profile env wins over the global value for the same key.
        assert_eq!(
            env.get("LOGOS_STORAGE_API_PORT").unwrap(),
            &OsString::from("8081")
        );
        // scaffold-owned base is preserved.
        assert_eq!(env.get("LOGOS_PROFILE").unwrap(), &OsString::from("alice"));
    }

    #[test]
    fn launch_env_file_vars_sourced_before_env_overrides() {
        // env_file is a base layer: global [basecamp.env] and per-profile env
        // both override it, while keys only in env_file pass through.
        let mut cfg = BasecampConfig::default();
        cfg.env.insert("SHARED".into(), "from-global".into());
        cfg.profiles.insert(
            "alice".into(),
            crate::model::BasecampProfile {
                env: [("PROFILE_ONLY".to_string(), "from-profile".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        let env_file_vars: BTreeMap<String, String> = [
            ("SHARED".to_string(), "from-file".to_string()),
            ("FILE_ONLY".to_string(), "kept".to_string()),
        ]
        .into_iter()
        .collect();
        let mut env = launch_env(
            Path::new("/p/alice"),
            "alice",
            Path::new("/tmp/lgs-t-alice"),
        );
        apply_launch_env_overrides(&mut env, &cfg, "alice", &env_file_vars, |_| None);
        // global env wins over env_file for the shared key.
        assert_eq!(env.get("SHARED").unwrap(), &OsString::from("from-global"));
        // env_file-only key survives.
        assert_eq!(env.get("FILE_ONLY").unwrap(), &OsString::from("kept"));
        // per-profile env applied.
        assert_eq!(
            env.get("PROFILE_ONLY").unwrap(),
            &OsString::from("from-profile")
        );
    }

    #[test]
    fn load_env_file_parses_dotenv_lines() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        fs::write(
            root.join("alice.env"),
            "# comment\n\nexport FOO=bar\nQUOTED=\"a b\"\nSINGLE='x'\n",
        )
        .unwrap();
        let vars = load_env_file(root, "alice.env").expect("load");
        assert_eq!(vars.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(vars.get("QUOTED").map(String::as_str), Some("a b"));
        assert_eq!(vars.get("SINGLE").map(String::as_str), Some("x"));
    }

    #[test]
    fn load_env_file_rejects_control_char_in_key() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        // A tab inside the key reaches `Command::env` and fails opaquely; the
        // loader must reject it up front with a located error.
        fs::write(root.join("bad.env"), "FO\tO=bar\n").unwrap();
        let err = load_env_file(root, "bad.env").unwrap_err();
        assert!(
            format!("{err}").contains("control characters"),
            "got: {err}"
        );
    }

    #[test]
    fn launch_env_append_uses_only_configured_when_no_inherited_value() {
        let mut cfg = BasecampConfig::default();
        cfg.env_append
            .insert("LD_LIBRARY_PATH".into(), vec!["/nix/store/x/lib".into()]);
        let mut env = launch_env(Path::new("/p/bob"), "bob", Path::new("/tmp/lgs-t-bob"));
        apply_launch_env_overrides(&mut env, &cfg, "bob", &BTreeMap::new(), |_| None);
        assert_eq!(
            env.get("LD_LIBRARY_PATH").unwrap(),
            &OsString::from("/nix/store/x/lib")
        );
    }

    #[test]
    fn launch_env_append_preserves_non_utf8_inherited_value() {
        // A non-UTF8 inherited value (valid on Unix) must survive the append
        // intact — building in OsString space, not via to_string_lossy.
        use std::os::unix::ffi::OsStringExt;
        let weird = OsString::from_vec(vec![b'/', 0x66, 0xff, b'/', b'l', b'i', b'b']); // "/f\xff/lib"
        let mut cfg = BasecampConfig::default();
        cfg.env_append
            .insert("LD_LIBRARY_PATH".into(), vec!["/nix/store/x/lib".into()]);
        let mut env = launch_env(Path::new("/p/bob"), "bob", Path::new("/tmp/lgs-t-bob"));
        let weird_for_closure = weird.clone();
        apply_launch_env_overrides(&mut env, &cfg, "bob", &BTreeMap::new(), move |k| {
            (k == "LD_LIBRARY_PATH").then(|| weird_for_closure.clone())
        });
        let mut expected = weird;
        expected.push(":/nix/store/x/lib");
        assert_eq!(env.get("LD_LIBRARY_PATH").unwrap(), &expected);
    }

    #[test]
    fn launch_env_profile_env_does_not_leak_across_profiles() {
        let mut cfg = BasecampConfig::default();
        cfg.profiles.insert(
            "alice".into(),
            crate::model::BasecampProfile {
                env: [("PORT".to_string(), "1".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        let mut bob_env = launch_env(Path::new("/p/bob"), "bob", Path::new("/tmp/lgs-t-bob"));
        apply_launch_env_overrides(&mut bob_env, &cfg, "bob", &BTreeMap::new(), |_| None);
        assert!(
            !bob_env.contains_key("PORT"),
            "alice's profile env must not leak to bob"
        );
    }

    #[test]
    fn launch_env_tmpdir_is_distinct_per_profile() {
        // The whole point of #89: alice and bob must not share a temp root,
        // or their `logos_token_<module>` sockets collide. The distinctness
        // now originates in `resolve_profile_runtime_dir` (launch_env just
        // exports what it is handed), so assert it at the source and then
        // confirm launch_env propagates it to both names.
        let tmp = tempdir().expect("tempdir");
        let alice_rt = resolve_profile_runtime_dir(tmp.path(), "alice", None);
        let bob_rt = resolve_profile_runtime_dir(tmp.path(), "bob", None);
        assert_ne!(alice_rt, bob_rt);

        let alice = launch_env(Path::new("/p/alice"), "alice", &alice_rt);
        let bob = launch_env(Path::new("/p/bob"), "bob", &bob_rt);
        assert_ne!(alice.get("TMPDIR"), bob.get("TMPDIR"));
        assert_ne!(alice.get("XDG_RUNTIME_DIR"), bob.get("XDG_RUNTIME_DIR"));
    }

    #[test]
    fn launch_env_runtime_dir_sets_tmpdir_and_xdg_runtime_dir() {
        let rt = Path::new("/tmp/lgs-alice");
        let env = launch_env(Path::new("/p/alice"), "alice", rt);
        assert_eq!(
            env.get("TMPDIR").unwrap(),
            &OsString::from("/tmp/lgs-alice")
        );
        assert_eq!(
            env.get("XDG_RUNTIME_DIR").unwrap(),
            &OsString::from("/tmp/lgs-alice")
        );
    }

    fn inherited_from(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| {
            vars.iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn wayland_display_relative_name_is_pinned_to_inherited_runtime_dir() {
        let mut env = launch_env(
            Path::new("/p/alice"),
            "alice",
            Path::new("/tmp/lgs-t-alice"),
        );
        pin_wayland_display(
            &mut env,
            inherited_from(&[
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ]),
        );
        assert_eq!(
            env.get("WAYLAND_DISPLAY").unwrap(),
            &OsString::from("/run/user/1000/wayland-0")
        );
        assert_eq!(
            env.get("XDG_RUNTIME_DIR").unwrap(),
            &OsString::from("/tmp/lgs-t-alice")
        );
    }

    #[test]
    fn wayland_display_left_alone_when_absolute_unset_or_unresolvable() {
        let cases: &[&[(&str, &str)]] = &[
            &[("XDG_RUNTIME_DIR", "/run/user/1000")],
            &[
                ("WAYLAND_DISPLAY", ""),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ],
            &[
                ("WAYLAND_DISPLAY", "/run/user/1000/wayland-1"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ],
            &[("WAYLAND_DISPLAY", "wayland-0")],
            &[
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("XDG_RUNTIME_DIR", "run/user"),
            ],
        ];
        for vars in cases {
            let mut env = launch_env(Path::new("/p/a"), "a", Path::new("/tmp/lgs-t-a"));
            pin_wayland_display(&mut env, inherited_from(vars));
            assert!(
                !env.contains_key("WAYLAND_DISPLAY"),
                "expected no WAYLAND_DISPLAY export for {vars:?}"
            );
        }
    }

    #[test]
    fn wayland_display_declared_in_scaffold_toml_wins_over_the_pin() {
        let mut cfg = BasecampConfig::default();
        cfg.profiles.insert(
            "alice".into(),
            crate::model::BasecampProfile {
                env: [("WAYLAND_DISPLAY".to_string(), "wayland-9".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        let inherited = inherited_from(&[
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ]);
        let mut env = launch_env(
            Path::new("/p/alice"),
            "alice",
            Path::new("/tmp/lgs-t-alice"),
        );
        pin_wayland_display(&mut env, &inherited);
        apply_launch_env_overrides(&mut env, &cfg, "alice", &BTreeMap::new(), &inherited);
        assert_eq!(
            env.get("WAYLAND_DISPLAY").unwrap(),
            &OsString::from("wayland-9")
        );
    }

    #[test]
    fn validate_profile_name_rejects_path_escapes() {
        for ok in ["alice", "bob", "carol-1", "team_2"] {
            assert!(validate_profile_name(ok).is_ok(), "should accept {ok:?}");
        }
        // Single-component names that would escape or misbehave when joined,
        // plus single-component names carrying control characters.
        for bad in [
            "", "..", ".", "a/b", "/abs", "../evil", "sub/../x", "a\nb", "a\tb",
        ] {
            assert!(validate_profile_name(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn resolve_profile_runtime_dir_prefers_config_over_default() {
        let mut cfg = BasecampConfig::default();
        cfg.profiles.insert(
            "alice".into(),
            crate::model::BasecampProfile {
                runtime_dir: Some("run/alice".into()),
                ..Default::default()
            },
        );
        // Configured path wins (project-relative -> joined to root) on any OS.
        assert_eq!(
            resolve_profile_runtime_dir(Path::new("/proj"), "alice", Some(&cfg)),
            PathBuf::from("/proj/run/alice")
        );
    }

    #[test]
    fn captured_relative_flake_ref_normalizes_to_the_discovered_form() {
        // Regression: `basecamp modules` persists in-project sources
        // relatively (`path:.#lgx`) while discovery yields the absolute
        // `path:/abs/root#lgx`. `compute_module_drift` compared the raw
        // strings, so a captured project-root flake was reported as
        // permanently "uncaptured" drift.
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let discovered = flake_ref(&BasecampSource::Flake(format!(
            "path:{}#lgx",
            canon.display()
        )));
        assert_eq!(normalize_flake_ref(root, "path:.#lgx"), discovered);
    }

    #[test]
    fn ensure_private_runtime_dir_creates_it_0700() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().expect("tempdir");
        let dir = tmp.path().join("rt");
        ensure_private_runtime_dir(&dir).expect("create");
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "got {:o}", mode & 0o777);
    }

    #[test]
    fn ensure_private_runtime_dir_tightens_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().expect("tempdir");
        let dir = tmp.path().join("rt");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();

        ensure_private_runtime_dir(&dir).expect("tighten");

        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "group/other bits survived: {:o}", mode);
    }

    #[test]
    fn ensure_private_runtime_dir_rejects_a_symlink() {
        // A pre-planted symlink in world-writable /tmp must not be followed —
        // it would redirect the modules' `logos_token_*` sockets.
        let tmp = tempdir().expect("tempdir");
        let target = tmp.path().join("elsewhere");
        fs::create_dir_all(&target).unwrap();
        let link = tmp.path().join("rt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = ensure_private_runtime_dir(&link).expect_err("symlink must be rejected");
        assert!(err.to_string().contains("symlink"), "got: {err}");
    }

    #[test]
    fn ensure_private_runtime_dir_rejects_a_non_directory() {
        let tmp = tempdir().expect("tempdir");
        let file = tmp.path().join("rt");
        fs::write(&file, b"x").unwrap();

        let err = ensure_private_runtime_dir(&file).expect_err("file must be rejected");
        assert!(err.to_string().contains("not a directory"), "got: {err}");
    }

    #[test]
    fn ensure_private_runtime_dir_is_idempotent() {
        let tmp = tempdir().expect("tempdir");
        let dir = tmp.path().join("rt");
        ensure_private_runtime_dir(&dir).expect("first");
        fs::write(dir.join("logos_token_x"), b"x").unwrap();
        ensure_private_runtime_dir(&dir).expect("second");
        assert!(dir.join("logos_token_x").exists(), "must not wipe contents");
    }

    #[test]
    fn default_runtime_dir_is_outside_the_project_tree() {
        // Regression: the Linux default used to be the in-profile `xdg-tmp`.
        // `launch` leaves Unix sockets there, and `nix build path:<root>#lgx`
        // refuses to copy a socket, so every install/launch after the first
        // one failed for a project-root flake.
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let rt = resolve_profile_runtime_dir(root, "alice", None);
        let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        assert!(
            !rt.starts_with(&canon_root),
            "runtime dir {} must not live inside the project tree {}",
            rt.display(),
            canon_root.display()
        );
        assert!(
            rt.to_string_lossy().ends_with("-alice"),
            "got {}",
            rt.display()
        );
        // Short enough for the macOS sun_path == 104 budget with room for a
        // `logos_token_<module>_<pid>` leaf.
        assert!(rt.as_os_str().len() < 60, "got {}", rt.display());
    }

    #[test]
    fn default_runtime_dir_is_project_scoped() {
        let a = tempdir().expect("tempdir");
        let b = tempdir().expect("tempdir");
        assert_ne!(
            resolve_profile_runtime_dir(a.path(), "alice", None),
            resolve_profile_runtime_dir(b.path(), "alice", None),
            "two project roots must not share a temp root"
        );
    }

    #[test]
    fn scrub_removes_legacy_in_profile_tmp_dir() {
        // Projects launched by an older scaffold still carry sockets under
        // `<profile>/xdg-tmp`; scrubbing lets them heal on the next launch.
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let profile_dir = root.join(".scaffold/basecamp/profiles/alice");
        let legacy = profile_dir.join("xdg-tmp");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("logos_token_pkg"), b"x").unwrap();

        scrub_profile_data_and_cache(root, &profile_dir).expect("scrub");

        assert!(!legacy.exists(), "legacy xdg-tmp must be scrubbed");
    }

    #[test]
    fn scrub_removes_xdg_data_and_cache_but_keeps_config() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let profile_dir = root.join(".scaffold/basecamp/profiles/alice");
        for xdg in ["xdg-data", "xdg-cache", "xdg-config"] {
            let d = profile_dir.join(xdg);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("sentinel"), b"x").unwrap();
        }

        scrub_profile_data_and_cache(root, &profile_dir).expect("scrub");

        assert!(!profile_dir.join("xdg-data").exists());
        assert!(!profile_dir.join("xdg-cache").exists());
        assert!(
            profile_dir.join("xdg-config/sentinel").exists(),
            "xdg-config must be preserved (profile state the user may have edited)"
        );
    }

    #[test]
    fn scrub_refuses_paths_outside_profiles_root() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        fs::create_dir_all(root.join(".scaffold/basecamp/profiles")).unwrap();
        // Adversarial: profile_dir points somewhere else entirely.
        let outside = tmp.path().join("not-a-profile");
        fs::create_dir_all(outside.join("xdg-data")).unwrap();
        fs::write(outside.join("xdg-data/precious"), b"keep").unwrap();

        let err = scrub_profile_data_and_cache(root, &outside).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("refusing to scrub"), "got: {msg}");
        assert!(
            outside.join("xdg-data/precious").exists(),
            "scrub must not touch anything when the safety check fails"
        );
    }

    #[test]
    fn launch_pid_roundtrips_and_missing_returns_none() {
        let tmp = tempdir().expect("tempdir");
        let path = tmp.path().join("nested/launch.state");
        assert!(read_launch_pid(&path).is_none(), "missing file → None");

        write_launch_pid(&path, 42).expect("write");
        assert_eq!(read_launch_pid(&path), Some(42));

        fs::write(&path, "garbage\n").unwrap();
        assert!(read_launch_pid(&path).is_none(), "malformed file → None");
    }

    #[test]
    fn write_launch_pid_leaves_no_tmp_file_on_success() {
        let tmp = tempdir().expect("tempdir");
        let path = tmp.path().join("launch.state");
        write_launch_pid(&path, 99).expect("write");
        // The atomic-write helper uses `<path>.state.tmp` as its staging file.
        assert!(
            !path.with_extension("state.tmp").exists(),
            "tmp file must be renamed, not left behind"
        );
    }

    #[test]
    fn scrub_succeeds_on_first_run_when_safe_root_doesnt_exist_yet() {
        // Regression: canonicalize() requires every component to exist. Before the
        // fix, a first-run scrub against a fresh project errored out because
        // `.scaffold/basecamp/profiles` hadn't been created yet.
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let profile_dir = root.join(".scaffold/basecamp/profiles/alice");
        fs::create_dir_all(profile_dir.join("xdg-data")).unwrap();
        fs::create_dir_all(profile_dir.join("xdg-cache")).unwrap();
        scrub_profile_data_and_cache(root, &profile_dir).expect("scrub");
        assert!(!profile_dir.join("xdg-data").exists());
    }

    #[test]
    fn canonicalize_under_errors_when_parent_is_missing() {
        // Silent fallback would be a safety-check bypass — verify we fail loudly.
        let tmp = tempdir().expect("tempdir");
        let err = canonicalize_under(&tmp.path().join("no/such/parent/alice")).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("canonicalize"), "got: {msg}");
    }

    #[test]
    fn basecamp_comm_candidates_truncate_to_15_bytes_like_proc_comm() {
        assert_eq!(
            basecamp_comm_candidates("/nix/store/xyz/bin/basecamp"),
            vec![
                "basecamp".to_string(),
                ".basecamp".to_string(),
                ".basecamp.elf".to_string()
            ]
        );
        // The name and each hidden twin are truncated independently, so the
        // dot costs one character of the 15-byte budget exactly like the kernel
        // would charge it — and two twins that collide after truncation are
        // one candidate.
        assert_eq!(
            basecamp_comm_candidates("/x/extremely-long-binary-name"),
            vec!["extremely-long-".to_string(), ".extremely-long".to_string()]
        );
    }

    fn touch_exe(root: &Path, rel: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(&p, "#!/bin/sh\n").expect("write");
    }

    /// Basecamp's dev build does not wrap the Qt app itself: `bin/LogosBasecamp`
    /// is the launcher that exports `QT_PLUGIN_PATH` / `QML2_IMPORT_PATH` /
    /// `LD_LIBRARY_PATH` and execs the hidden `bin/.LogosBasecamp`. Selecting the
    /// hidden binary directly starts an app with no Qt environment.
    #[test]
    fn resolve_basecamp_binary_picks_the_entry_point_of_each_stack() {
        // Dev `#app` and Linux portable `#bin-bundle-dir`: the launcher, never
        // the hidden binary it execs.
        let dev = tempdir().expect("tempdir");
        touch_exe(dev.path(), "bin/LogosBasecamp");
        touch_exe(dev.path(), "bin/.LogosBasecamp");
        touch_exe(dev.path(), "bin/.LogosBasecamp.elf");
        assert_eq!(
            resolve_basecamp_binary(dev.path()).expect("dev resolves"),
            dev.path().join("bin/LogosBasecamp"),
            "must launch the wrapper that execs the hidden binary"
        );

        // macOS portable bundle: only the `.app` payload exists.
        let mac = tempdir().expect("tempdir");
        touch_exe(mac.path(), "LogosBasecamp.app/Contents/MacOS/LogosBasecamp");
        assert_eq!(
            resolve_basecamp_binary(mac.path()).expect("bundle resolves"),
            mac.path()
                .join("LogosBasecamp.app/Contents/MacOS/LogosBasecamp"),
        );

        // `#bin-appimage`: a single AppImage at the output root, no `bin/`.
        let appimage = tempdir().expect("tempdir");
        touch_exe(appimage.path(), "logos-basecamp.AppImage");
        assert_eq!(
            resolve_basecamp_binary(appimage.path()).expect("appimage resolves"),
            appimage.path().join("logos-basecamp.AppImage"),
        );

        // Nothing recognisable: a named error, not a silent empty path. The
        // 0.1.x launcher name is no longer an entry point scaffold knows.
        let empty = tempdir().expect("tempdir");
        touch_exe(empty.path(), "bin/logos-basecamp");
        let err = resolve_basecamp_binary(empty.path()).expect_err("0.1.x layout is unsupported");
        assert!(err.to_string().contains("bin/LogosBasecamp"), "got: {err}");
    }

    /// Basecamp's dev build installs `bin/LogosBasecamp` as a shell
    /// wrapper that `exec`s the hidden `bin/.LogosBasecamp`, so the process
    /// `launch` records reports the dotted name even though we execed the
    /// undotted path. Matching only the resolved basename makes
    /// `pid_comm_matches` fail, `launch` skips `kill_process_tree`, and the
    /// previous instance survives holding the profile's sockets — silently.
    #[test]
    fn basecamp_comm_candidates_cover_the_dev_wrapper_indirection() {
        let candidates = basecamp_comm_candidates("/nix/store/xyz/bin/LogosBasecamp");
        assert!(
            candidates.iter().any(|c| c == ".LogosBasecamp"),
            "the wrapper's real binary must be a candidate, got: {candidates:?}"
        );
        // And the reverse: pointed straight at the hidden binary, the launcher
        // name is still a candidate.
        let from_hidden = basecamp_comm_candidates("/nix/store/xyz/bin/.LogosBasecamp");
        assert!(
            from_hidden.iter().any(|c| c == "LogosBasecamp"),
            "the launcher name must be a candidate, got: {from_hidden:?}"
        );
    }

    /// The Linux portable bundle's launcher execs `bin/.LogosBasecamp.elf`, which
    /// the kernel reports as `.LogosBasecamp.` (15 bytes). Missing it made
    /// `launch` skip the kill on every portable-stack relaunch.
    #[test]
    fn basecamp_comm_candidates_cover_the_portable_bundle_elf() {
        let candidates = basecamp_comm_candidates("/nix/store/xyz/bin/LogosBasecamp");
        assert!(
            candidates.iter().any(|c| c == ".LogosBasecamp."),
            "the bundle's hidden .elf must be a candidate, got: {candidates:?}"
        );
        let from_elf = basecamp_comm_candidates("/nix/store/xyz/bin/.LogosBasecamp.elf");
        assert!(
            from_elf.iter().any(|c| c == "LogosBasecamp"),
            "the launcher name must be a candidate, got: {from_elf:?}"
        );
    }

    #[test]
    fn basecamp_comm_candidates_stay_distinct_after_truncation() {
        // The dot is what separates the two candidates, and truncation keeps
        // the leading character, so they cannot collapse into one — but a
        // duplicate would silently make the "any candidate matches" check do
        // redundant work, so the invariant is worth pinning.
        for bin in [
            "/x/LogosBasecamp",
            "/x/.LogosBasecamp",
            "/x/.aaaaaaaaaaaaaaaaaaaaaa",
            "/x/a",
        ] {
            let candidates = basecamp_comm_candidates(bin);
            let mut deduped = candidates.clone();
            deduped.sort();
            deduped.dedup();
            assert_eq!(
                candidates.len(),
                deduped.len(),
                "candidates for {bin} must be distinct, got {candidates:?}"
            );
        }
    }

    #[test]
    fn pid_comm_matches_returns_false_for_reserved_pid_0() {
        // PID 0 is reserved and `ps -p 0` reliably fails, standing in for any PID
        // where we can't recover a comm — the helper must fail closed so the kill
        // path is skipped rather than firing at a wrong target.
        assert!(!pid_comm_matches(0, &["basecamp".to_string()]));
    }

    #[test]
    fn pid_comm_matches_is_false_for_an_empty_candidate_set() {
        // Defensive: an empty set must never match the live process, or a
        // resolution bug upstream of here would turn into an unguarded kill.
        assert!(!pid_comm_matches(std::process::id(), &[]));
    }

    #[test]
    fn seed_profiles_is_idempotent() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path().join("profiles");
        seed_profiles(&root, &["alice"], None).expect("first");
        // Drop a sentinel file inside the xdg-data dir; a second seed must not delete it.
        let sentinel = root
            .join("alice/xdg-data")
            .join(BASECAMP_XDG_APP_SUBPATH_DEV)
            .join("keep-me.txt");
        fs::write(&sentinel, b"hi").expect("write sentinel");
        seed_profiles(&root, &["alice"], None).expect("second");
        assert!(
            sentinel.exists(),
            "second seed must not scrub existing contents"
        );
    }

    // ---- build-portable helpers ----

    #[test]
    fn build_portable_nix_invocation_path_ref_cds_into_flake_dir() {
        let inv =
            build_portable_nix_invocation("path:/abs/to/foo#lgx-portable", &[], "lgx-portable");
        assert_eq!(inv.cwd_override.as_deref(), Some(Path::new("/abs/to/foo")));
        assert_eq!(
            inv.args,
            vec!["build", ".#lgx-portable", "--print-out-paths"]
        );
    }

    #[test]
    fn build_portable_nix_invocation_remote_ref_stays_in_project_root() {
        let inv = build_portable_nix_invocation("github:foo/bar#lgx-portable", &[], "lgx-portable");
        assert!(
            inv.cwd_override.is_none(),
            "remote refs must not override cwd"
        );
        assert_eq!(
            inv.args,
            vec!["build", "github:foo/bar#lgx-portable", "--print-out-paths"]
        );
    }

    #[test]
    fn build_portable_nix_invocation_remote_ref_without_fragment_pins_variant() {
        // A captured remote ref that omits `#<attr>` must still build the
        // requested variant — otherwise nix builds the flake's default package.
        let inv = build_portable_nix_invocation("github:foo/bar", &[], "lgx");
        assert!(inv.cwd_override.is_none());
        assert_eq!(
            inv.args,
            vec!["build", "github:foo/bar#lgx", "--print-out-paths"]
        );
    }

    #[test]
    fn build_portable_nix_invocation_does_not_use_out_link() {
        // Spec: `nix build` without `-o`, so the default `./result-<attr>` symlink
        // lands next to the flake. No `--out-link`, no `--no-link`.
        let inv = build_portable_nix_invocation("path:/abs/a#lgx-portable", &[], "lgx-portable");
        for forbidden in ["-o", "--out-link", "--no-link"] {
            assert!(
                !inv.args.iter().any(|a| a == forbidden),
                "argv must not contain `{forbidden}`: {:?}",
                inv.args
            );
        }
    }

    #[test]
    fn build_portable_nix_invocation_inserts_overrides_before_print_out_paths() {
        let inv = build_portable_nix_invocation(
            "path:/abs/ui#lgx-portable",
            &[("core".to_string(), "path:/abs/core".to_string())],
            "lgx-portable",
        );
        assert_eq!(
            inv.args,
            vec![
                "build",
                ".#lgx-portable",
                "--override-input",
                "core",
                "path:/abs/core",
                "--print-out-paths",
            ]
        );
    }

    #[test]
    fn build_portable_resolve_path_returns_canonical_absolute_lgx() {
        let tmp = tempdir().expect("tempdir");
        let p = tmp.path().join("module.lgx");
        fs::write(&p, b"fake lgx").unwrap();
        let got = build_portable_resolve_path(&p).expect("ok");
        assert!(got.is_absolute(), "got: {}", got.display());
        assert_eq!(got.canonicalize().unwrap(), p.canonicalize().unwrap());
    }

    #[test]
    fn build_portable_resolve_path_rejects_non_lgx_extension() {
        let tmp = tempdir().expect("tempdir");
        let p = tmp.path().join("module.txt");
        fs::write(&p, b"not lgx").unwrap();
        let err = build_portable_resolve_path(&p).unwrap_err();
        assert!(
            format!("{err}").contains("not a .lgx file"),
            "expected extension-rejection hint, got: {err}"
        );
    }

    // ---- normalize_flake_ref (I2 fix) ----

    #[test]
    fn normalize_flake_ref_rewrites_relative_path_to_path_scheme() {
        let tmp = tempdir().expect("tempdir");
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        let got = normalize_flake_ref(tmp.path(), "./sub#lgx-portable");
        assert!(got.starts_with("path:"), "got: {got}");
        assert!(got.ends_with("#lgx-portable"), "got: {got}");
        let canon = sub.canonicalize().unwrap();
        assert!(
            got.contains(canon.to_str().unwrap()),
            "expected canonical sub path in {got}"
        );
    }

    #[test]
    fn normalize_flake_ref_rewrites_absolute_path_to_path_scheme() {
        let tmp = tempdir().expect("tempdir");
        let sub = tmp.path().join("abs-sub");
        fs::create_dir_all(&sub).unwrap();
        let abs_spec = format!("{}#lgx", sub.display());
        let got = normalize_flake_ref(Path::new("/"), &abs_spec);
        assert!(got.starts_with("path:"), "got: {got}");
        assert!(got.ends_with("#lgx"), "got: {got}");
    }

    #[test]
    fn normalize_flake_ref_passes_through_scheme_refs() {
        let tmp = tempdir().expect("tempdir");
        for input in [
            "path:/abs/p#lgx",
            "github:foo/bar#lgx-portable",
            "git+https://example/r#lgx",
            "https://example/archive.tar.gz#lgx",
            "gitlab:foo/bar#lgx",
        ] {
            assert_eq!(
                normalize_flake_ref(tmp.path(), input),
                input,
                "scheme ref must pass through unchanged"
            );
        }
    }

    #[test]
    fn normalize_flake_ref_preserves_missing_fragment() {
        let tmp = tempdir().expect("tempdir");
        let sub = tmp.path().join("nofrag");
        fs::create_dir_all(&sub).unwrap();
        let got = normalize_flake_ref(tmp.path(), "./nofrag");
        assert!(
            got.starts_with("path:") && !got.contains('#'),
            "no fragment means no `#` in output: {got}"
        );
    }

    #[test]
    fn normalize_flake_ref_absolutizes_relative_path_scheme_refs() {
        // Relative `path:./sub#lgx` persisted to scaffold.toml must be
        // re-anchored to project_root so downstream nix invocations see a
        // single absolute `path:<abs>#lgx` shape.
        let tmp = tempdir().expect("tempdir");
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();

        let got = normalize_flake_ref(tmp.path(), "path:./sub#lgx");
        assert!(got.starts_with("path:/"), "got: {got}");
        assert!(got.ends_with("#lgx"), "got: {got}");
        let canon = sub.canonicalize().unwrap();
        assert!(
            got.contains(canon.to_str().unwrap()),
            "expected canonical sub path in {got}"
        );

        let got_root = normalize_flake_ref(tmp.path(), "path:.#lgx");
        let canon_root = tmp.path().canonicalize().unwrap();
        assert!(
            got_root.contains(canon_root.to_str().unwrap()),
            "expected canonical root in {got_root}"
        );
    }

    #[test]
    fn relativize_flake_ref_rewrites_in_project_absolute_refs() {
        let tmp = tempdir().expect("tempdir");
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        let canon_sub = sub.canonicalize().unwrap();
        let abs_ref = format!("path:{}#lgx", canon_sub.display());

        let got = relativize_flake_ref(tmp.path(), &abs_ref);
        assert_eq!(got, "path:./sub#lgx", "got: {got}");
    }

    #[test]
    fn relativize_flake_ref_rewrites_project_root_as_dot() {
        let tmp = tempdir().expect("tempdir");
        let canon_root = tmp.path().canonicalize().unwrap();
        let got = relativize_flake_ref(tmp.path(), &format!("path:{}#lgx", canon_root.display()));
        assert_eq!(got, "path:.#lgx", "got: {got}");
    }

    #[test]
    fn relativize_flake_ref_preserves_out_of_project_refs() {
        let tmp_proj = tempdir().expect("proj tempdir");
        let tmp_out = tempdir().expect("out tempdir");
        let canon_out = tmp_out.path().canonicalize().unwrap();
        let abs_ref = format!("path:{}#lgx", canon_out.display());

        let got = relativize_flake_ref(tmp_proj.path(), &abs_ref);
        assert_eq!(got, abs_ref, "out-of-project ref must stay absolute");
    }

    #[test]
    fn relativize_flake_ref_passes_through_non_path_refs() {
        let tmp = tempdir().expect("tempdir");
        for input in [
            "github:foo/bar#lgx",
            "git+https://example/r#lgx",
            "path:./already-relative#lgx",
        ] {
            assert_eq!(
                relativize_flake_ref(tmp.path(), input),
                input,
                "non-abs-path ref must pass through unchanged"
            );
        }
    }

    #[test]
    fn module_entry_to_source_normalizes_relative_flake_refs() {
        let tmp = tempdir().expect("tempdir");
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        let entry = ModuleEntry {
            flake: "path:./sub#lgx".to_string(),
            role: ModuleRole::Project,
            standalone_app: None,
        };
        match module_entry_to_source(tmp.path(), &entry) {
            BasecampSource::Flake(f) => {
                assert!(f.starts_with("path:/"), "got: {f}");
                let canon = sub.canonicalize().unwrap();
                assert!(f.contains(canon.to_str().unwrap()), "got: {f}");
            }
            other => panic!("expected Flake source, got {other:?}"),
        }
    }

    #[test]
    fn variant_output_subdir_keeps_portable_name_for_backcompat() {
        // `lgx-portable` must keep the historical `portable/` dir (docs + the
        // AppImage hand-load workflow reference it); other variants use the
        // bare attr name.
        assert_eq!(variant_output_subdir("lgx-portable"), "portable");
        assert_eq!(variant_output_subdir("lgx"), "lgx");
    }

    #[test]
    fn normalize_build_variants_rejects_empty_unknown_and_dedupes() {
        // Empty (public-API misuse) is rejected rather than silently building
        // nothing.
        assert!(normalize_build_variants(vec![]).is_err());
        // Unknown attrs — including path-separator values that would escape
        // `.scaffold/basecamp/` via `remove_dir_all` — are rejected.
        assert!(normalize_build_variants(vec!["bogus".into()]).is_err());
        assert!(normalize_build_variants(vec!["../escape".into()]).is_err());
        // Duplicates collapse, first-seen order preserved.
        assert_eq!(
            normalize_build_variants(vec!["lgx".into(), "lgx".into(), "lgx-portable".into(),])
                .unwrap(),
            vec!["lgx".to_string(), "lgx-portable".to_string()]
        );
    }

    // ---- resolve_sibling_overrides (I1 fix) — exercised via the command paths;
    //      a focused test pins the helper's Path-source short-circuit ----

    /// `basecamp build --module <ui>` builds one module, but that module's
    /// `path:../<sibling>` inputs still need the sibling's override. With only
    /// the selected module in the pool nix resolved `path:../minimal` inside
    /// the store copy (`/nix/store/minimal/flake.nix ... forbidden in pure
    /// evaluation mode`), so the pool must be every captured project module.
    #[test]
    fn sibling_overrides_need_the_unselected_sibling_in_the_pool() {
        let tmp = tempdir().expect("tempdir");
        let ui = tmp.path().join("ui");
        let minimal = tmp.path().join("minimal");
        fs::create_dir_all(&ui).unwrap();
        fs::create_dir_all(&minimal).unwrap();
        fs::write(
            ui.join("flake.nix"),
            "{ inputs = { minimal.url = \"path:../minimal\"; }; }\n",
        )
        .unwrap();
        let ui_src = BasecampSource::Flake(format!("path:{}#lgx-portable", ui.display()));
        let minimal_src = BasecampSource::Flake(format!("path:{}#lgx-portable", minimal.display()));
        assert!(
            sibling_overrides_for(&ui_src, std::slice::from_ref(&ui_src)).is_empty(),
            "the selected module alone cannot supply its sibling"
        );
        let overrides = sibling_overrides_for(&ui_src, &[minimal_src, ui_src.clone()]);
        assert_eq!(overrides.len(), 1, "{overrides:?}");
        assert_eq!(overrides[0].0, "minimal");
    }

    #[test]
    fn resolve_sibling_overrides_returns_empty_for_isolated_flake() {
        let only = BasecampSource::Flake("path:/abs/alone#lgx".to_string());
        let got =
            resolve_sibling_overrides(&only, std::slice::from_ref(&only), "path:/abs/alone#lgx");
        assert!(got.is_empty(), "no siblings → no overrides");
    }

    #[test]
    fn probe_sibling_overrides_keys_by_input_name_not_dirname() {
        // Target's flake.nix declares `tictactoe_solo_ai.url = "path:../logos-tictactoe-solo-ai"`.
        // The sibling dir on disk is `logos-tictactoe-solo-ai`. Override must
        // key by the input name `tictactoe_solo_ai`, not the dirname — nix
        // would warn + ignore the latter.
        let tmp = tempdir().expect("tempdir");
        let target = tmp.path().join("ui");
        let sibling = tmp.path().join("logos-tictactoe-solo-ai");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::write(
            target.join("flake.nix"),
            r#"{
  inputs.tictactoe_solo_ai.url = "path:../logos-tictactoe-solo-ai";
  outputs = { ... }: {};
}"#,
        )
        .unwrap();

        let siblings: Vec<&Path> = vec![&sibling];
        let overrides = probe_sibling_overrides(&target, &siblings);
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].0, "tictactoe_solo_ai");
        assert!(overrides[0].1.starts_with("path:/"));
        assert!(overrides[0].1.ends_with("logos-tictactoe-solo-ai"));
    }

    #[test]
    fn probe_sibling_overrides_handles_bare_inputs_block_form() {
        // `inputs = { foo.url = "..."; }` — bare `foo.url` without `inputs.` prefix.
        let tmp = tempdir().expect("tempdir");
        let target = tmp.path().join("ui");
        let sibling = tmp.path().join("core");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::write(
            target.join("flake.nix"),
            r#"{
  inputs = {
    core.url = "path:../core";
    nixpkgs.url = "github:NixOS/nixpkgs";
  };
  outputs = { ... }: {};
}"#,
        )
        .unwrap();

        let siblings: Vec<&Path> = vec![&sibling];
        let overrides = probe_sibling_overrides(&target, &siblings);
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].0, "core");
    }

    #[test]
    fn probe_sibling_overrides_skips_non_sibling_path_refs() {
        // Input references `path:../other` but `other` isn't one of the
        // siblings we know about on disk → no override emitted. Safer than
        // emitting a bogus path and triggering a second nix failure.
        let tmp = tempdir().expect("tempdir");
        let target = tmp.path().join("ui");
        fs::create_dir_all(&target).unwrap();
        fs::write(
            target.join("flake.nix"),
            r#"{ inputs.other.url = "path:../other"; outputs = {}: {}; }"#,
        )
        .unwrap();

        assert!(probe_sibling_overrides(&target, &[]).is_empty());
    }

    #[test]
    fn probe_sibling_overrides_skips_non_path_inputs() {
        let tmp = tempdir().expect("tempdir");
        let target = tmp.path().join("ui");
        fs::create_dir_all(&target).unwrap();
        fs::write(
            target.join("flake.nix"),
            r#"{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs";
  inputs.lib.url = "path:./lib";
  outputs = {...}: {};
}"#,
        )
        .unwrap();
        assert!(probe_sibling_overrides(&target, &[]).is_empty());
    }

    #[test]
    fn probe_sibling_overrides_returns_empty_when_no_flake_nix() {
        let tmp = tempdir().expect("tempdir");
        assert!(probe_sibling_overrides(tmp.path(), &[]).is_empty());
    }

    #[test]
    fn parse_path_dotdot_inputs_extracts_input_name_and_sibling_stem() {
        let got = parse_path_dotdot_inputs(
            r#"{
  inputs.foo.url = "path:../foo";
  inputs = {
    bar_baz.url = "path:../shared-bar-baz";
  };
}"#,
        );
        assert_eq!(got.len(), 2);
        assert!(got.contains(&("foo".to_string(), "foo".to_string())));
        assert!(got.contains(&("bar_baz".to_string(), "shared-bar-baz".to_string())));
    }

    // ---- `basecamp modules` helpers (manifest walking + dep resolution) ----

    fn entry_for(flake: &str) -> ModuleEntry {
        ModuleEntry {
            flake: flake.to_string(),
            role: ModuleRole::Project,
            standalone_app: None,
        }
    }

    #[test]
    fn topo_order_empty_returns_empty() {
        let modules: std::collections::BTreeMap<String, ModuleEntry> =
            std::collections::BTreeMap::new();
        assert!(topo_order_project_modules(Path::new("/"), &modules).is_empty());
    }

    #[test]
    fn topo_order_single_module_returns_singleton() {
        let tmp = tempdir().expect("tempdir");
        let d = tmp.path().join("only");
        seed_module_metadata(&d, "only", &[]);
        let mut modules = std::collections::BTreeMap::new();
        modules.insert(
            "only".to_string(),
            entry_for(&format!("path:{}#lgx", d.display())),
        );
        assert_eq!(
            topo_order_project_modules(tmp.path(), &modules),
            vec!["only".to_string()]
        );
    }

    #[test]
    fn topo_order_emits_dep_before_dependent() {
        // A declares dep on B; build-portable load order must be [B, A] so
        // basecamp can resolve B's symbols before loading A.
        let tmp = tempdir().expect("tempdir");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        seed_module_metadata(&a, "a", &["b"]);
        seed_module_metadata(&b, "b", &[]);
        let mut modules = std::collections::BTreeMap::new();
        modules.insert(
            "a".to_string(),
            entry_for(&format!("path:{}#lgx", a.display())),
        );
        modules.insert(
            "b".to_string(),
            entry_for(&format!("path:{}#lgx", b.display())),
        );
        assert_eq!(
            topo_order_project_modules(tmp.path(), &modules),
            vec!["b".to_string(), "a".to_string()]
        );
    }

    #[test]
    fn topo_order_handles_three_level_chain() {
        let tmp = tempdir().expect("tempdir");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        seed_module_metadata(&a, "a", &["b"]);
        seed_module_metadata(&b, "b", &["c"]);
        seed_module_metadata(&c, "c", &[]);
        let mut modules = std::collections::BTreeMap::new();
        for (name, dir) in [("a", &a), ("b", &b), ("c", &c)] {
            modules.insert(
                name.to_string(),
                entry_for(&format!("path:{}#lgx", dir.display())),
            );
        }
        assert_eq!(
            topo_order_project_modules(tmp.path(), &modules),
            vec!["c".to_string(), "b".to_string(), "a".to_string()]
        );
    }

    #[test]
    fn topo_order_sorts_peers_alphabetically_for_determinism() {
        // A depends on both b and c; b and c have no deps between each other.
        // Emit peers alphabetically so build-portable output is reproducible.
        let tmp = tempdir().expect("tempdir");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        seed_module_metadata(&a, "a", &["b", "c"]);
        seed_module_metadata(&b, "b", &[]);
        seed_module_metadata(&c, "c", &[]);
        let mut modules = std::collections::BTreeMap::new();
        for (name, dir) in [("a", &a), ("b", &b), ("c", &c)] {
            modules.insert(
                name.to_string(),
                entry_for(&format!("path:{}#lgx", dir.display())),
            );
        }
        assert_eq!(
            topo_order_project_modules(tmp.path(), &modules),
            vec!["b".to_string(), "c".to_string(), "a".to_string()]
        );
    }

    #[test]
    fn topo_order_ignores_non_project_deps() {
        // A declares `delivery_module` as a dep but delivery_module isn't
        // in the project-module set (it's a role=Dependency entry). The
        // dep doesn't participate in project ordering.
        let tmp = tempdir().expect("tempdir");
        let a = tmp.path().join("a");
        seed_module_metadata(&a, "a", &["delivery_module"]);
        let mut modules = std::collections::BTreeMap::new();
        modules.insert(
            "a".to_string(),
            entry_for(&format!("path:{}#lgx", a.display())),
        );
        assert_eq!(
            topo_order_project_modules(tmp.path(), &modules),
            vec!["a".to_string()]
        );
    }

    #[test]
    fn topo_order_breaks_cycle_with_stable_fallback() {
        // A <-> B cycle. Shouldn't deadlock; fall back to emitting the
        // cycle members in alphabetical order so the output is at least
        // deterministic even if it won't load correctly.
        let tmp = tempdir().expect("tempdir");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        seed_module_metadata(&a, "a", &["b"]);
        seed_module_metadata(&b, "b", &["a"]);
        let mut modules = std::collections::BTreeMap::new();
        modules.insert(
            "a".to_string(),
            entry_for(&format!("path:{}#lgx", a.display())),
        );
        modules.insert(
            "b".to_string(),
            entry_for(&format!("path:{}#lgx", b.display())),
        );
        let got = topo_order_project_modules(tmp.path(), &modules);
        assert_eq!(got.len(), 2);
        assert!(got.contains(&"a".to_string()) && got.contains(&"b".to_string()));
    }

    fn seed_module_metadata(dir: &Path, name: &str, deps: &[&str]) {
        let metadata = serde_json::json!({
            "name": name,
            "version": "1.0.0",
            "type": "core",
            "main": "plugin",
            "dependencies": deps,
        });
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("metadata.json"), metadata.to_string()).unwrap();
    }

    fn write_flake_lock(dir: &Path, text: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("flake.lock"), text).unwrap();
    }

    #[test]
    fn resolve_dep_from_project_flake_lock_returns_github_ref_for_plain_input() {
        let tmp = tempdir().expect("tempdir");
        write_flake_lock(
            tmp.path(),
            r#"{
  "nodes": {
    "root": { "inputs": { "delivery_module": "delivery_module" } },
    "delivery_module": {
      "locked": {
        "type": "github",
        "owner": "logos-co",
        "repo": "logos-delivery-module",
        "rev": "abc123"
      }
    }
  }
}"#,
        );
        let got = resolve_dep_from_project_flake_lock(tmp.path(), "delivery_module");
        assert_eq!(
            got.as_deref(),
            Some("github:logos-co/logos-delivery-module/abc123#lgx")
        );
    }

    #[test]
    fn resolve_dep_from_project_flake_lock_returns_none_for_follows_array_input() {
        // Nix emits `"inputs": { "shared": ["foo", "bar"] }` when a flake
        // declares `inputs.shared.follows = "foo/bar"`. That value is an
        // array, not a string node-id — resolver must return None.
        let tmp = tempdir().expect("tempdir");
        write_flake_lock(
            tmp.path(),
            r#"{
  "nodes": {
    "root": { "inputs": { "shared": ["foo", "bar"] } }
  }
}"#,
        );
        assert_eq!(
            resolve_dep_from_project_flake_lock(tmp.path(), "shared"),
            None
        );
    }

    #[test]
    fn resolve_dep_from_project_flake_lock_returns_none_for_non_github_locked_type() {
        let tmp = tempdir().expect("tempdir");
        write_flake_lock(
            tmp.path(),
            r#"{
  "nodes": {
    "root": { "inputs": { "local_lib": "local_lib" } },
    "local_lib": {
      "locked": { "type": "path", "path": "/abs/local_lib" }
    }
  }
}"#,
        );
        assert_eq!(
            resolve_dep_from_project_flake_lock(tmp.path(), "local_lib"),
            None
        );
    }

    #[test]
    fn resolve_dep_from_project_flake_lock_returns_none_when_input_missing() {
        let tmp = tempdir().expect("tempdir");
        write_flake_lock(
            tmp.path(),
            r#"{
  "nodes": {
    "root": { "inputs": { "other": "other" } },
    "other": {
      "locked": { "type": "github", "owner": "x", "repo": "y", "rev": "z" }
    }
  }
}"#,
        );
        assert_eq!(
            resolve_dep_from_project_flake_lock(tmp.path(), "delivery_module"),
            None
        );
    }

    #[test]
    fn resolve_dep_from_project_flake_lock_returns_none_when_file_missing() {
        let tmp = tempdir().expect("tempdir");
        // No flake.lock written at all.
        assert_eq!(
            resolve_dep_from_project_flake_lock(tmp.path(), "delivery_module"),
            None
        );
    }

    #[test]
    fn resolve_dep_from_project_flake_lock_returns_none_for_malformed_json() {
        let tmp = tempdir().expect("tempdir");
        write_flake_lock(tmp.path(), "{ this is not valid json");
        assert_eq!(
            resolve_dep_from_project_flake_lock(tmp.path(), "delivery_module"),
            None
        );
    }

    #[test]
    fn resolve_dep_from_project_flake_lock_follows_suffixed_node_id() {
        // When two inputs share a name, nix renames the second to `<name>_2`
        // and the root inputs entry points at that suffixed node-id. The
        // declared input name (the root inputs key) is still the plain name.
        let tmp = tempdir().expect("tempdir");
        write_flake_lock(
            tmp.path(),
            r#"{
  "nodes": {
    "root": { "inputs": { "delivery_module": "delivery_module_2" } },
    "delivery_module_2": {
      "locked": {
        "type": "github",
        "owner": "logos-co",
        "repo": "logos-delivery-module",
        "rev": "def456"
      }
    }
  }
}"#,
        );
        assert_eq!(
            resolve_dep_from_project_flake_lock(tmp.path(), "delivery_module").as_deref(),
            Some("github:logos-co/logos-delivery-module/def456#lgx")
        );
    }

    #[test]
    fn read_source_metadata_dependencies_parses_array() {
        let tmp = tempdir().expect("tempdir");
        seed_module_metadata(tmp.path(), "mymod", &["delivery_module", "storage_module"]);
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let deps: Vec<String> = read_source_metadata_dependencies(&src)
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(
            deps,
            vec!["delivery_module".to_string(), "storage_module".to_string()]
        );
    }

    /// Basecamp 0.3.0 accepts `{name, version, signer}` objects next to plain
    /// names, and an `optional_dependencies` list. Reading strings only would
    /// silently drop the object entries and never capture their flakes.
    #[test]
    fn read_source_metadata_dependencies_reads_object_and_optional_entries() {
        let tmp = tempdir().expect("tempdir");
        let metadata = serde_json::json!({
            "name": "mymod",
            "dependencies": [
                "delivery_module",
                {"name": "storage_module", "version": ">=0.3.0"},
                {"version": "1.0.0"},
            ],
            "optional_dependencies": ["liblogos_rln_module", {"name": "delivery_module"}],
        });
        fs::write(tmp.path().join("metadata.json"), metadata.to_string()).unwrap();
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let deps = read_source_metadata_dependencies(&src);
        let dep = |name: &str, optional: bool| DeclaredDependency {
            name: name.to_string(),
            optional,
        };
        assert_eq!(
            deps,
            vec![
                dep("delivery_module", false),
                dep("storage_module", false),
                dep("liblogos_rln_module", true),
            ],
            "nameless entries are skipped and a required name is not re-added as optional"
        );
    }

    #[test]
    fn resolve_manifest_dependencies_skips_unresolvable_optional_deps() {
        let tmp = tempdir().expect("tempdir");
        let metadata = serde_json::json!({
            "name": "mymod",
            "dependencies": ["delivery_module"],
            "optional_dependencies": ["no_such_module"],
        });
        fs::write(tmp.path().join("metadata.json"), metadata.to_string()).unwrap();
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let added = resolve_manifest_dependencies(&[src], &BTreeMap::new())
            .expect("an unresolvable optional dep must not fail capture");
        assert!(added.contains_key("delivery_module"));
        assert!(!added.contains_key("no_such_module"));
    }

    #[test]
    fn read_source_metadata_dependencies_returns_empty_for_missing_metadata() {
        let tmp = tempdir().expect("tempdir");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        assert!(read_source_metadata_dependencies(&src).is_empty());
    }

    #[test]
    fn read_source_metadata_dependencies_returns_empty_for_path_sources() {
        let src = BasecampSource::Path("/abs/prebuilt.lgx".to_string());
        assert!(read_source_metadata_dependencies(&src).is_empty());
    }

    #[test]
    fn read_source_metadata_dependencies_returns_empty_for_remote_flakes() {
        let src = BasecampSource::Flake("github:foo/bar#lgx".to_string());
        assert!(read_source_metadata_dependencies(&src).is_empty());
    }

    #[test]
    fn resolve_manifest_dependencies_falls_back_to_scaffold_default() {
        let tmp = tempdir().expect("tempdir");
        seed_module_metadata(tmp.path(), "mymod", &["delivery_module"]);
        let project = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));

        let captured = std::collections::BTreeMap::new();
        let new_entries = resolve_manifest_dependencies(&[project], &captured).expect("ok");
        let entry = new_entries
            .get("delivery_module")
            .expect("delivery resolved");
        assert_eq!(entry.role, ModuleRole::Dependency);
        assert!(
            entry.flake.contains("logos-delivery-module"),
            "expected scaffold default delivery ref, got {}",
            entry.flake,
        );
    }

    #[test]
    fn resolve_manifest_dependencies_silently_skips_preinstalled_modules() {
        let tmp = tempdir().expect("tempdir");
        seed_module_metadata(
            tmp.path(),
            "mymod",
            &["capability_module", "package_manager"],
        );
        let project = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let new_entries =
            resolve_manifest_dependencies(&[project], &std::collections::BTreeMap::new())
                .expect("ok");
        assert!(
            new_entries.is_empty(),
            "preinstalled modules must not be captured"
        );
    }

    /// The bundled set is basecamp's, and it changes with the release: 0.3.0
    /// folded `main_ui` into the app and added `modules_state`; 0.4.0 added
    /// `intents_module`, `app_manager_ui` and `storage_module`. Every bundled
    /// name has to be skipped or `basecamp modules` goes hunting for a flake
    /// ref that does not exist (or captures a second storage node).
    #[test]
    fn resolve_manifest_dependencies_skips_the_0_4_0_bundled_module_names() {
        let tmp = tempdir().expect("tempdir");
        seed_module_metadata(
            tmp.path(),
            "mymod",
            &[
                "package_downloader",
                "modules_state",
                "capability_module",
                "intents_module",
                "app_manager_ui",
                "storage_module",
            ],
        );
        let project = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let new_entries =
            resolve_manifest_dependencies(&[project], &std::collections::BTreeMap::new())
                .expect("ok");
        assert!(
            new_entries.is_empty(),
            "modules basecamp bundles must not be captured, got: {:?}",
            new_entries.keys().collect::<Vec<_>>()
        );
    }

    /// The default companion pin is not free to float: the `lgpm` rev in
    /// `DEFAULT_LGPM_PIN` validates Merkle content hashes on install, which
    /// only packages built by `logos-module-builder` 0.2.x or later /
    /// `nix-bundle-lgx` carry. A ref without the `#lgx` fragment would also break the resolver,
    /// which builds the attr as given.
    #[test]
    fn default_delivery_module_ref_targets_the_lgx_output_at_a_pinned_rev() {
        let (_, flake) = BASECAMP_DEPENDENCIES
            .iter()
            .find(|(name, _)| *name == "delivery_module")
            .expect("delivery_module default");
        assert!(
            flake.ends_with("#lgx"),
            "default must build the dev `.lgx` output, got {flake}"
        );
        let rev = flake
            .trim_start_matches("github:logos-co/logos-delivery-module/")
            .trim_end_matches("#lgx");
        assert_eq!(
            rev.len(),
            40,
            "default must pin a full commit sha, got {rev}"
        );
        assert!(
            rev.chars().all(|c| c.is_ascii_hexdigit()),
            "default must pin a commit sha, not a branch or tag, got {rev}"
        );
    }

    #[test]
    fn resolve_manifest_dependencies_skips_names_already_in_captured_table() {
        // V-4 fix: a dep name that already has a `[modules]` entry
        // (regardless of role) is silently skipped. vpavlin's repro: yolo
        // declares `storage_module` as a dep; the user captured
        // logos-storage-module as a project source via explicit --flake,
        // which resolves to module_name `storage_module`. The resolver must
        // see that and skip it.
        let tmp = tempdir().expect("tempdir");
        // `storage_module` itself is bundled since basecamp 0.4.0, so the skip
        // is exercised with a name basecamp does not ship.
        seed_module_metadata(tmp.path(), "yolo", &["chat_module"]);
        let project = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));

        let mut captured = std::collections::BTreeMap::new();
        captured.insert(
            "chat_module".to_string(),
            ModuleEntry {
                flake: "github:logos-co/logos-chat-module/abc123#lgx".to_string(),
                role: ModuleRole::Project,
                standalone_app: None,
            },
        );

        let new_entries = resolve_manifest_dependencies(&[project], &captured).expect("ok");
        assert!(
            new_entries.is_empty(),
            "dep already in captured table must not produce a new entry"
        );
    }

    #[test]
    fn resolve_manifest_dependencies_fails_fast_on_unresolved_dep() {
        let tmp = tempdir().expect("tempdir");
        seed_module_metadata(tmp.path(), "mymod", &["no_such_module"]);
        let project = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));

        let captured = std::collections::BTreeMap::new();
        let err = resolve_manifest_dependencies(&[project], &captured).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("no_such_module") && msg.contains("unresolved"),
            "expected fail-fast error naming the dep, got: {msg}"
        );
        assert!(
            msg.contains("basecamp modules --flake") && msg.contains("[modules.<name>]"),
            "expected both user-side fixes in error, got: {msg}"
        );
        assert!(
            msg.contains("basecamp docs"),
            "compatibility-related errors must point at `basecamp docs`, got: {msg}"
        );
    }

    #[test]
    fn resolve_manifest_dependencies_tolerates_mutual_cycle() {
        // Two project sources that each declare the other as a metadata.json
        // dependency. The resolver must not recurse indefinitely: each module
        // is already in `captured` as a project source, so the "already keyed"
        // check silently skips the cross-references. Produces no new deps,
        // completes in bounded time, no stack overflow.
        let tmp_a = tempdir().expect("tempdir a");
        seed_module_metadata(tmp_a.path(), "a_mod", &["b_mod"]);
        let src_a = BasecampSource::Flake(format!("path:{}#lgx", tmp_a.path().display()));

        let tmp_b = tempdir().expect("tempdir b");
        seed_module_metadata(tmp_b.path(), "b_mod", &["a_mod"]);
        let src_b = BasecampSource::Flake(format!("path:{}#lgx", tmp_b.path().display()));

        // Both modules have already been captured as project sources (the
        // normal capture flow keys them into `captured` before dep walking).
        let mut captured = std::collections::BTreeMap::new();
        captured.insert(
            "a_mod".to_string(),
            ModuleEntry {
                flake: format!("path:{}#lgx", tmp_a.path().display()),
                role: ModuleRole::Project,
                standalone_app: None,
            },
        );
        captured.insert(
            "b_mod".to_string(),
            ModuleEntry {
                flake: format!("path:{}#lgx", tmp_b.path().display()),
                role: ModuleRole::Project,
                standalone_app: None,
            },
        );

        let new_entries =
            resolve_manifest_dependencies(&[src_a, src_b], &captured).expect("no error on cycle");
        assert!(
            new_entries.is_empty(),
            "mutual cycle between already-captured projects must not produce dep entries, got {:?}",
            new_entries
        );
    }

    #[test]
    fn github_flake_ref_rev_extracts_middle_segment() {
        assert_eq!(
            github_flake_ref_rev("github:logos-co/logos-delivery-module/1fde1566#lgx"),
            Some("1fde1566")
        );
        assert_eq!(
            github_flake_ref_rev("github:foo/bar/1.0.0#lgx"),
            Some("1.0.0")
        );
    }

    #[test]
    fn github_flake_ref_rev_returns_none_for_non_github() {
        assert_eq!(github_flake_ref_rev("path:/abs#lgx"), None);
        assert_eq!(github_flake_ref_rev("github:foo/bar#lgx"), None);
    }

    fn write_metadata(dir: &Path, name: &str) {
        fs::write(
            dir.join("metadata.json"),
            format!("{{\"name\": \"{name}\", \"dependencies\": []}}"),
        )
        .expect("write metadata.json");
    }

    fn seed_basecamp_project(root: &Path) -> Project {
        let scaffold_toml = r#"[scaffold]
version = "0.2.0"
cache_root = "cache"

[repos.lez]
source = "s"
pin = "q"

[repos.spel]
source = "s"
pin = "q"

[repos.basecamp]
source = "https://example/basecamp"
pin = "deadbeef"
build = "nix-flake"
attr = "app"
"#;
        fs::write(root.join("scaffold.toml"), scaffold_toml).expect("write scaffold.toml");
        load_project_at(root)
    }

    fn load_project_at(root: &Path) -> Project {
        let text = fs::read_to_string(root.join("scaffold.toml")).expect("read");
        let cfg = crate::config::parse_config(&text).expect("parse");
        Project {
            root: root.to_path_buf(),
            config: cfg,
        }
    }

    #[test]
    fn cmd_basecamp_modules_writes_project_entries_into_scaffold_toml() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        // Source dir with metadata.json so derive_module_name reads it exactly.
        let src_dir = root.join("tictactoe");
        fs::create_dir_all(&src_dir).unwrap();
        write_metadata(&src_dir, "tictactoe_core");

        let project = seed_basecamp_project(root);
        let probe = FakeProbe::new(&[]);
        cmd_basecamp_modules(
            project,
            Vec::new(),
            vec![format!("path:{}#lgx", src_dir.display())],
            false,
            &probe,
        )
        .expect("modules ok");

        let text = fs::read_to_string(root.join("scaffold.toml")).unwrap();
        assert!(
            text.contains("[modules.tictactoe_core]"),
            "expected new module entry, got:\n{text}"
        );
        assert!(text.contains("role = \"project\""));
        // Auto-captured in-project flake refs are persisted in relative form
        // so the committed scaffold.toml is portable across clones/CI.
        assert!(
            text.contains("flake = \"path:./tictactoe#lgx\""),
            "expected relative flake ref, got:\n{text}"
        );
    }

    #[test]
    fn cmd_basecamp_modules_is_idempotent_on_rerun() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let src_dir = root.join("mod");
        fs::create_dir_all(&src_dir).unwrap();
        write_metadata(&src_dir, "mod_name");

        let flake = format!("path:{}#lgx", src_dir.display());
        let project = seed_basecamp_project(root);
        let probe = FakeProbe::new(&[]);
        cmd_basecamp_modules(project, Vec::new(), vec![flake.clone()], false, &probe)
            .expect("first run");

        let first = fs::read_to_string(root.join("scaffold.toml")).unwrap();
        let project2 = load_project_at(root);
        cmd_basecamp_modules(project2, Vec::new(), vec![flake], false, &probe).expect("second run");
        let second = fs::read_to_string(root.join("scaffold.toml")).unwrap();

        assert_eq!(first, second, "re-running modules should be a no-op");
    }

    #[test]
    fn cmd_basecamp_modules_preserves_existing_entry_for_same_module_name() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let src_dir = root.join("mod");
        fs::create_dir_all(&src_dir).unwrap();
        write_metadata(&src_dir, "shared_name");

        // Pre-seed scaffold.toml with an entry under `shared_name` that points
        // to a _different_ flake. Running modules against the local source
        // must NOT overwrite that entry (user intent wins).
        let scaffold_toml = r#"[scaffold]
version = "0.2.0"
cache_root = "cache"

[repos.lez]
source = "s"
pin = "q"

[repos.spel]
source = "s"
pin = "q"

[repos.basecamp]
source = "https://example/basecamp"
pin = "deadbeef"
build = "nix-flake"
attr = "app"

[modules.shared_name]
flake = "github:custom/fork/abc123#lgx"
role = "dependency"
"#;
        fs::write(root.join("scaffold.toml"), scaffold_toml).unwrap();

        let project = load_project_at(root);
        let probe = FakeProbe::new(&[]);
        cmd_basecamp_modules(
            project,
            Vec::new(),
            vec![format!("path:{}#lgx", src_dir.display())],
            false,
            &probe,
        )
        .expect("modules ok");

        let text = fs::read_to_string(root.join("scaffold.toml")).unwrap();
        assert!(
            text.contains("flake = \"github:custom/fork/abc123#lgx\""),
            "pre-existing entry must be preserved, got:\n{text}"
        );
        assert!(
            text.contains("role = \"dependency\""),
            "pre-existing role must be preserved, got:\n{text}"
        );
    }

    #[test]
    fn derive_module_name_reads_path_flake_metadata_name() {
        let tmp = tempdir().expect("tempdir");
        write_metadata(tmp.path(), "tictactoe_core");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let (name, note) = derive_module_name(&src).expect("derive ok");
        assert_eq!(name, "tictactoe_core");
        assert!(
            note.is_none(),
            "no assumption note when metadata is present"
        );
    }

    #[test]
    fn derive_module_name_path_flake_without_metadata_errors() {
        let tmp = tempdir().expect("tempdir");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let err = derive_module_name(&src).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("metadata.json"),
            "expected metadata.json in error, got: {msg}"
        );
    }

    #[test]
    fn derive_module_name_lgx_file_reads_sibling_metadata() {
        let tmp = tempdir().expect("tempdir");
        write_metadata(tmp.path(), "my_module");
        let lgx = tmp.path().join("my_module.lgx");
        fs::write(&lgx, b"stub").expect("write lgx");
        let src = BasecampSource::Path(lgx.display().to_string());
        let (name, note) = derive_module_name(&src).expect("derive ok");
        assert_eq!(name, "my_module");
        assert!(note.is_none());
    }

    #[test]
    fn derive_module_name_lgx_file_without_metadata_falls_back_to_stem_with_note() {
        let tmp = tempdir().expect("tempdir");
        let lgx = tmp.path().join("stem_only.lgx");
        fs::write(&lgx, b"stub").expect("write lgx");
        let src = BasecampSource::Path(lgx.display().to_string());
        let (name, note) = derive_module_name(&src).expect("derive ok");
        assert_eq!(name, "stem_only");
        let note = note.expect("expected assumption note on stem fallback");
        assert_eq!(note.inferred_name, "stem_only");
        assert!(note.flake_ref.contains("stem_only.lgx"));
    }

    #[test]
    fn derive_module_name_github_strips_logos_prefix_and_snake_cases() {
        let src =
            BasecampSource::Flake("github:logos-co/logos-delivery-module/abc123#lgx".to_string());
        let (name, note) = derive_module_name(&src).expect("derive ok");
        assert_eq!(name, "delivery_module");
        let note = note.expect("assumption note expected for github flake");
        assert_eq!(note.inferred_name, "delivery_module");
    }

    #[test]
    fn derive_module_name_github_non_logos_prefix_replaces_dashes_only() {
        let src = BasecampSource::Flake("github:jimmy/claw-module/def#lgx".to_string());
        let (name, note) = derive_module_name(&src).expect("derive ok");
        assert_eq!(name, "claw_module");
        assert!(note.is_some());
    }

    #[test]
    fn derive_module_name_lowercases_mixed_case_metadata_name() {
        let tmp = tempdir().expect("tempdir");
        write_metadata(tmp.path(), "TicTacToe");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let (name, _) = derive_module_name(&src).expect("derive ok");
        assert_eq!(name, "tictactoe", "name must be lowercased");
    }

    #[test]
    fn derive_module_name_lowercases_github_derivation() {
        let src = BasecampSource::Flake("github:logos-co/Logos-Foo/abc#lgx".to_string());
        let (name, note) = derive_module_name(&src).expect("derive ok");
        assert_eq!(name, "foo");
        assert_eq!(
            note.expect("note").inferred_name,
            "foo",
            "assumption note reports the normalized name, not the raw slug"
        );
    }

    #[test]
    fn derive_module_name_rejects_section_header_injection() {
        let tmp = tempdir().expect("tempdir");
        write_metadata(
            tmp.path(),
            // Section-header injection attempt — `]`, `[`, `\n` all forbidden.
            "x]\\n[basecamp.modules.evil",
        );
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let err = derive_module_name(&src).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("module name") || msg.contains("invalid"),
            "error should flag the invalid name: {msg}"
        );
        assert!(
            msg.contains("[modules]") && !msg.contains("hand-edit `[basecamp.modules]`"),
            "error remediation must use the current top-level module schema: {msg}"
        );
    }

    #[test]
    fn derive_module_name_rejects_real_newline_in_metadata_name() {
        let tmp = tempdir().expect("tempdir");
        // JSON string with an embedded real newline (serde_json parses \n as newline).
        fs::write(
            tmp.path().join("metadata.json"),
            "{\"name\": \"evil\\n[basecamp.modules.attacker\", \"dependencies\": []}",
        )
        .expect("write metadata");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let err = derive_module_name(&src).unwrap_err();
        assert!(err.to_string().contains("module name"), "{err}");
    }

    #[test]
    fn derive_module_name_rejects_path_traversal_name() {
        let tmp = tempdir().expect("tempdir");
        write_metadata(tmp.path(), "../evil");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let err = derive_module_name(&src).unwrap_err();
        assert!(err.to_string().contains("module name"), "{err}");
    }

    #[test]
    fn derive_module_name_rejects_path_separator_name() {
        let tmp = tempdir().expect("tempdir");
        write_metadata(tmp.path(), "a/b");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let err = derive_module_name(&src).unwrap_err();
        assert!(err.to_string().contains("module name"), "{err}");
    }

    #[test]
    fn derive_module_name_rejects_leading_dash() {
        let tmp = tempdir().expect("tempdir");
        write_metadata(tmp.path(), "-x");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let err = derive_module_name(&src).unwrap_err();
        assert!(err.to_string().contains("module name"), "{err}");
    }

    #[test]
    fn derive_module_name_rejects_whitespace_in_name() {
        let tmp = tempdir().expect("tempdir");
        write_metadata(tmp.path(), "has space");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let err = derive_module_name(&src).unwrap_err();
        assert!(err.to_string().contains("module name"), "{err}");
    }

    #[test]
    fn derive_module_name_accepts_valid_snake_case() {
        let tmp = tempdir().expect("tempdir");
        write_metadata(tmp.path(), "tictactoe_solo_ai");
        let src = BasecampSource::Flake(format!("path:{}#lgx", tmp.path().display()));
        let (name, _) = derive_module_name(&src).expect("derive ok");
        assert_eq!(name, "tictactoe_solo_ai");
    }

    #[test]
    fn assumption_note_line_contains_flake_ref_and_inferred_name() {
        let note = AssumptionNote {
            flake_ref: "github:logos-co/logos-foo/abc#lgx".to_string(),
            inferred_name: "foo".to_string(),
        };
        let line = assumption_note_line(&note);
        assert!(
            line.contains("github:logos-co/logos-foo/abc#lgx") && line.contains("foo"),
            "note line missing ref or name: {line}"
        );
        assert!(
            line.contains("scaffold.toml"),
            "note line should point user at scaffold.toml: {line}"
        );
        assert!(
            line.contains("[modules]") && !line.contains("[basecamp.modules]"),
            "note line must use the current top-level module schema: {line}"
        );
    }

    #[test]
    fn swap_flake_attr_rewrites_matching_suffix() {
        assert_eq!(
            swap_flake_attr("path:/abs/foo#lgx", "lgx", "lgx-portable"),
            "path:/abs/foo#lgx-portable"
        );
        assert_eq!(
            swap_flake_attr(
                "github:logos-co/logos-delivery-module/1.0.0#lgx",
                "lgx",
                "lgx-portable"
            ),
            "github:logos-co/logos-delivery-module/1.0.0#lgx-portable"
        );
    }

    #[test]
    fn swap_flake_attr_leaves_non_matching_attr_untouched() {
        assert_eq!(
            swap_flake_attr("path:/abs#lgx-dev", "lgx", "lgx-portable"),
            "path:/abs#lgx-dev"
        );
        assert_eq!(
            swap_flake_attr("path:/abs", "lgx", "lgx-portable"),
            "path:/abs"
        );
    }

    // ---- basecamp develop (nix_develop_target) ----

    #[test]
    fn nix_develop_target_strips_output_fragment_for_github_default_shell() {
        // The module's stored flake addresses its `#lgx` *output*; `nix
        // develop` wants the bare flake (default dev shell).
        let root = Path::new("/proj");
        assert_eq!(
            nix_flake_target(root, "github:logos-co/swap-module/1.0.0#lgx", None),
            "github:logos-co/swap-module/1.0.0"
        );
    }

    #[test]
    fn nix_develop_target_appends_requested_dev_shell_attr() {
        let root = Path::new("/proj");
        assert_eq!(
            nix_flake_target(root, "github:logos-co/swap-module#lgx", Some("dev")),
            "github:logos-co/swap-module#dev"
        );
    }

    #[test]
    fn nix_develop_target_absolutizes_relative_path_flakes() {
        // A relative `path:` module ref must be absolutized (same as the
        // launch/install paths) so `nix develop` resolves it regardless of
        // the invocation cwd. Use the project root as a real dir.
        let tmp = tempfile::tempdir().expect("tempdir");
        let sub = tmp.path().join("swap-module");
        std::fs::create_dir_all(&sub).unwrap();
        let target = nix_flake_target(tmp.path(), "path:./swap-module#lgx", None);
        let expected = format!("path:{}", sub.canonicalize().unwrap().display());
        assert_eq!(target, expected);
        // Dev-shell attr is re-attached after absolutization.
        let with_attr = nix_flake_target(tmp.path(), "path:./swap-module#lgx", Some("dev"));
        assert_eq!(with_attr, format!("{expected}#dev"));
    }

    // ---- doctor helpers (github_ref_part_label, infer_module_name_from_flake_ref) ----

    #[test]
    fn github_ref_part_label_recognizes_commit() {
        assert_eq!(
            github_ref_part_label("github:owner/repo/a746cdbc521f72ee22c5a4856fd17a9802bb9d69#lgx"),
            Some("commit a746cdbc521f".to_string())
        );
    }

    #[test]
    fn github_ref_part_label_recognizes_tag() {
        assert_eq!(
            github_ref_part_label("github:logos-co/logos-delivery-module/1.0.0#lgx"),
            Some("tag 1.0.0".to_string())
        );
        assert_eq!(
            github_ref_part_label("github:logos-co/logos-delivery-module/tutorial-v1#lgx"),
            Some("tag tutorial-v1".to_string())
        );
    }

    #[test]
    fn github_ref_part_label_returns_none_for_non_github() {
        assert_eq!(github_ref_part_label("path:/abs/sub#lgx"), None);
        assert_eq!(github_ref_part_label("git+https://example#lgx"), None);
    }

    #[test]
    fn infer_module_name_from_github() {
        assert_eq!(
            infer_module_name_from_flake_ref("github:logos-co/logos-delivery-module/1.0.0#lgx"),
            Some("delivery_module".to_string())
        );
    }

    #[test]
    fn infer_module_name_from_path() {
        assert_eq!(
            infer_module_name_from_flake_ref("path:/abs/tictactoe-ui-cpp#lgx"),
            Some("tictactoe_ui_cpp".to_string())
        );
    }
}
