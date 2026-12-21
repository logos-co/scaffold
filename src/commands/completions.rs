//! Shell tab completion for `lgs` / `logos-scaffold`.
//!
//! Three ways in, from least to most effort for the user:
//!
//! 1. Automatic. An interactive `lgs` run (stdin and stderr are terminals, not
//!    CI) installs or refreshes the script for the user's shell, but only into
//!    a directory that shell already loads completions from, so no rc file is
//!    touched: bash-completion's user directory, fish's `completions`
//!    directory, or a zsh `fpath` directory the user can write (Homebrew's
//!    `site-functions`, oh-my-zsh's `completions`). Scripts are stamped with
//!    the scaffold version and rewritten after an upgrade, so new commands
//!    complete too. `LOGOS_SCAFFOLD_NO_AUTO_COMPLETIONS=1` turns it off.
//! 2. `lgs completions install`: the same, plus the one rc-file change a shell
//!    sometimes needs (zsh without a writable `fpath` directory, bash without
//!    the bash-completion package), written as a marked block.
//! 3. `lgs completions <shell>` prints the script, for anything else.

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context};
use clap_complete::{generate, Shell};

use crate::cli::cli_command;
use crate::DynResult;

/// Set to `1` to keep interactive runs from installing completions.
pub(crate) const NO_AUTO_ENV: &str = "LOGOS_SCAFFOLD_NO_AUTO_COMPLETIONS";

/// Every script scaffold writes carries this marker plus its version.
const STAMP: &str = "logos-scaffold completions";

/// Delimits what `install` adds to an rc file, so it is added once and easy to
/// find (and delete) by hand.
const RC_BEGIN: &str = "# >>> logos-scaffold completions >>>";
const RC_END: &str = "# <<< logos-scaffold completions <<<";

pub(crate) fn cmd_completions(shell: Shell) -> DynResult<()> {
    io::stdout().write_all(script(shell)?.as_bytes())?;
    Ok(())
}

/// The completion script for `shell`, covering both binary names and stamped
/// with the scaffold version.
pub(crate) fn script(shell: Shell) -> DynResult<String> {
    match shell {
        // fish loads `<command>.fish` per command name, so each name gets a
        // native script; printed together for a single-file install.
        Shell::Fish => Ok(format!(
            "{}\n{}",
            script_for_name(shell, "lgs")?,
            generated(shell, "logos-scaffold")?
        )),
        _ => script_for_name(shell, "lgs"),
    }
}

/// The script one installed file holds, for the command `name` it is loaded
/// for (bash and zsh: one script covers both names; fish: per name).
fn script_for_name(shell: Shell, name: &str) -> DynResult<String> {
    let script = match shell {
        Shell::Fish => generated(shell, name)?,
        _ => patch_for_alias(&generated(shell, "lgs")?, shell),
    };
    Ok(stamp(&script))
}

fn generated(shell: Shell, name: &str) -> DynResult<String> {
    let mut cmd = cli_command();
    let mut buf: Vec<u8> = Vec::new();
    generate(shell, &mut cmd, name, &mut buf);
    String::from_utf8(buf).context("shell completion generator produced non-UTF-8 output")
}

fn version_stamp() -> String {
    format!("# {STAMP} {}", env!("CARGO_PKG_VERSION"))
}

/// Insert the version stamp after the first line (zsh needs `#compdef` first).
fn stamp(script: &str) -> String {
    let (first, rest) = script.split_once('\n').unwrap_or((script, ""));
    format!("{first}\n{}\n{rest}", version_stamp())
}

fn patch_for_alias(script: &str, shell: Shell) -> String {
    match shell {
        Shell::Bash => {
            let trimmed = script.trim_end_matches('\n');
            format!("{trimmed}\ncomplete -F _lgs -o bashdefault -o default logos-scaffold\n")
        }
        Shell::Zsh => {
            // Extend the `#compdef` directive so that loading `_lgs` from
            // `fpath` registers both names. A trailing `compdef _lgs
            // logos-scaffold` would only fire on first autoload of `_lgs`,
            // leaving the alias uncompletable until the user first tabs on `lgs`.
            if let Some(rest) = script.strip_prefix("#compdef lgs\n") {
                format!("#compdef lgs logos-scaffold\n{rest}")
            } else {
                let trimmed = script.trim_end_matches('\n');
                format!("{trimmed}\ncompdef _lgs logos-scaffold\n")
            }
        }
        _ => script.to_string(),
    }
}

/// The shells scaffold knows how to install completions for.
pub(crate) fn supported_shell(name: &str) -> Option<Shell> {
    match name {
        "bash" => Some(Shell::Bash),
        "zsh" => Some(Shell::Zsh),
        "fish" => Some(Shell::Fish),
        _ => None,
    }
}

/// The user's login shell, from `$SHELL`.
fn detect_shell() -> Option<Shell> {
    let shell = std::env::var_os("SHELL")?;
    let name = Path::new(&shell).file_name()?.to_str()?.to_string();
    supported_shell(&name)
}

/// Where things live for one user. Separated out so tests can point it at a
/// temporary home.
#[derive(Clone, Debug)]
pub(crate) struct Env {
    pub(crate) home: PathBuf,
    /// bash-completion's user directory, as bash-completion itself resolves it:
    /// `${BASH_COMPLETION_USER_DIR:-${XDG_DATA_HOME:-~/.local/share}/bash-completion}/completions`.
    pub(crate) bash_dir: PathBuf,
    pub(crate) xdg_config: PathBuf,
    /// scaffold's own cache (`${XDG_CACHE_HOME:-~/.cache}/logos-scaffold`).
    pub(crate) cache: PathBuf,
    /// oh-my-zsh's install directory (`$ZSH`, else `~/.oh-my-zsh`).
    pub(crate) omz: PathBuf,
    /// zsh's `fpath` without any rc file (`zsh -f`), empty when unknown.
    pub(crate) zsh_fpath: Vec<PathBuf>,
}

impl Env {
    fn from_process() -> Option<Self> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let abs_var = |var: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let xdg_data = abs_var("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        Some(Self {
            bash_dir: abs_var("BASH_COMPLETION_USER_DIR")
                .unwrap_or_else(|| xdg_data.join("bash-completion"))
                .join("completions"),
            xdg_config: abs_var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
            cache: abs_var("XDG_CACHE_HOME")
                .unwrap_or_else(|| home.join(".cache"))
                .join("logos-scaffold"),
            omz: abs_var("ZSH").unwrap_or_else(|| home.join(".oh-my-zsh")),
            zsh_fpath: Vec::new(),
            home,
        })
    }

    fn with_zsh_fpath(mut self) -> Self {
        if let Ok(out) = Command::new("zsh")
            .args(["-f", "-c", "print -rl -- $fpath"])
            .output()
        {
            self.zsh_fpath = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .map(PathBuf::from)
                .collect();
        }
        self
    }

    /// Records which files this shell's completions were installed to.
    fn record_path(&self, shell: Shell) -> PathBuf {
        self.cache
            .join(format!("completions-{}", shell_name(shell)))
    }
}

/// A plan to make tab completion work for one shell.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// One script per binary name (fish and bash look them up by command name;
    /// zsh's single `_lgs` covers both through its `#compdef` line).
    pub(crate) files: Vec<PathBuf>,
    /// An rc-file block the shell needs to see those files, if any.
    pub(crate) rc: Option<(PathBuf, String)>,
}

/// Where completions go automatically: a directory under `$HOME` that the
/// shell already loads completions from, so no rc file is touched and nothing
/// outside the user's home is ever written (not even as root, where system
/// completion directories are writable). `None` when the shell has no such
/// place.
pub(crate) fn auto_plan(shell: Shell, env: &Env) -> Option<Plan> {
    match shell {
        Shell::Bash => env.bash_dir.starts_with(&env.home).then(|| Plan {
            files: vec![
                env.bash_dir.join("lgs"),
                env.bash_dir.join("logos-scaffold"),
            ],
            rc: None,
        }),
        Shell::Fish => {
            let dir = env.xdg_config.join("fish/completions");
            dir.starts_with(&env.home).then(|| Plan {
                files: vec![dir.join("lgs.fish"), dir.join("logos-scaffold.fish")],
                rc: None,
            })
        }
        Shell::Zsh => zsh_dir(env, true).map(|dir| Plan {
            files: vec![dir.join("_lgs")],
            rc: None,
        }),
        _ => None,
    }
}

/// A directory zsh already loads completions from and the user can write:
/// oh-my-zsh's `completions`, else the first writable `fpath` entry. With
/// `home_only` (the automatic route) both must be under `$HOME`; the explicit
/// `completions install` may also use a shared one such as Homebrew's
/// `share/zsh/site-functions`, since the user asked and the path is printed.
fn zsh_dir(env: &Env, home_only: bool) -> Option<PathBuf> {
    let allowed = |dir: &Path| !home_only || dir.starts_with(&env.home);
    if env.omz.join("oh-my-zsh.sh").is_file() && allowed(&env.omz) {
        return Some(env.omz.join("completions"));
    }
    env.zsh_fpath
        .iter()
        .find(|dir| allowed(dir) && dir.is_dir() && is_writable_dir(dir))
        .cloned()
}

/// Whether this process may create files in `dir`. Asks the kernel
/// (`access(2)`) instead of creating a probe file.
fn is_writable_dir(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the call's duration.
    unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// The plan `lgs completions install` carries out: the automatic location
/// when there is one, else a shared directory the shell loads (zsh), else a
/// user directory plus the rc block the shell needs.
pub(crate) fn install_plan(shell: Shell, env: &Env) -> DynResult<Plan> {
    let plan = match shell {
        Shell::Zsh => auto_plan(shell, env)
            .or_else(|| {
                zsh_dir(env, false).map(|dir| Plan {
                    files: vec![dir.join("_lgs")],
                    rc: None,
                })
            })
            .unwrap_or_else(|| {
                let dir = env.home.join(".zfunc");
                Plan {
                    files: vec![dir.join("_lgs")],
                    rc: Some((
                        env.home.join(".zshrc"),
                        "fpath=(~/.zfunc $fpath)\nautoload -Uz compinit && compinit\n".to_string(),
                    )),
                }
            }),
        Shell::Bash => {
            let mut plan = Plan {
                files: vec![
                    env.bash_dir.join("lgs"),
                    env.bash_dir.join("logos-scaffold"),
                ],
                rc: None,
            };
            // bash-completion loads the user directory on demand; without it,
            // source the script from ~/.bashrc instead.
            if !bash_completion_loader_present() {
                plan.rc = Some((
                    env.home.join(".bashrc"),
                    format!("[ -f \"{0}\" ] && . \"{0}\"\n", plan.files[0].display()),
                ));
            }
            plan
        }
        Shell::Fish => {
            let dir = env.xdg_config.join("fish/completions");
            Plan {
                files: vec![dir.join("lgs.fish"), dir.join("logos-scaffold.fish")],
                rc: None,
            }
        }
        other => bail!("completions install supports bash, zsh and fish, not {other}"),
    };
    Ok(plan)
}

fn bash_completion_loader_present() -> bool {
    [
        "/usr/share/bash-completion/bash_completion",
        "/etc/bash_completion",
        "/opt/homebrew/etc/profile.d/bash_completion.sh",
        "/usr/local/etc/profile.d/bash_completion.sh",
    ]
    .iter()
    .any(|p| Path::new(p).is_file())
}

/// Whether every file of `plan` holds this version's script.
fn up_to_date(files: &[PathBuf]) -> bool {
    let stamp = version_stamp();
    !files.is_empty()
        && files.iter().all(|f| {
            fs::read_to_string(f).is_ok_and(|text| text.lines().take(2).any(|l| l == stamp))
        })
}

/// A file scaffold may overwrite: missing, or one it wrote itself.
fn ours_or_absent(path: &Path) -> bool {
    match fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .take(2)
            .any(|l| l.starts_with(&format!("# {STAMP} "))),
        Err(_) => !path.exists(),
    }
}

/// Write the plan's scripts (and rc block). Returns whether anything changed.
pub(crate) fn apply(shell: Shell, plan: &Plan) -> DynResult<bool> {
    let mut changed = false;
    for file in &plan.files {
        let name = file
            .file_stem()
            .and_then(|n| n.to_str())
            .map(|n| n.trim_start_matches('_'))
            .filter(|n| *n == "logos-scaffold")
            .unwrap_or("lgs");
        let script = script_for_name(shell, name)?;
        if fs::read_to_string(file).is_ok_and(|t| t == script) {
            continue;
        }
        if !ours_or_absent(file) {
            bail!(
                "{} exists and was not written by logos-scaffold; remove it or run `lgs \
                 completions {}` and install the script by hand",
                file.display(),
                shell_name(shell)
            );
        }
        let dir = file.parent().context("completion path has no parent")?;
        fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
        crate::state::write_text_atomic(file, &script)
            .with_context(|| format!("failed to write {}", file.display()))?;
        // The shell reads it, possibly as another user (a shared fpath dir).
        set_mode_644(file);
        changed = true;
    }
    if let Some((rc, block)) = &plan.rc {
        let text = fs::read_to_string(rc).unwrap_or_default();
        if !text.contains(RC_BEGIN) {
            let sep = if text.is_empty() || text.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            let new = format!("{text}{sep}\n{RC_BEGIN}\n{block}{RC_END}\n");
            crate::state::write_text_atomic(rc, &new)
                .with_context(|| format!("failed to update {}", rc.display()))?;
            changed = true;
        }
    }
    Ok(changed)
}

/// What an earlier install (automatic or `completions install`) wrote for
/// this shell. `Some(vec![])` means "looked, there is no automatic place";
/// `None` means nothing is recorded yet.
fn read_record(env: &Env, shell: Shell) -> Option<Vec<PathBuf>> {
    let text = fs::read_to_string(env.record_path(shell)).ok()?;
    let mut lines = text.lines();
    // A record from another scaffold version is re-resolved, so a change in
    // where completions belong is picked up after an upgrade.
    if lines.next() != Some(env!("CARGO_PKG_VERSION")) {
        return None;
    }
    Some(lines.filter(|l| !l.is_empty()).map(PathBuf::from).collect())
}

fn write_record(env: &Env, shell: Shell, files: &[PathBuf]) {
    let mut text = format!("{}\n", env!("CARGO_PKG_VERSION"));
    for f in files {
        text.push_str(&format!("{}\n", f.display()));
    }
    let _ = fs::create_dir_all(&env.cache);
    let _ = fs::write(env.record_path(shell), text);
}

#[cfg(unix)]
fn set_mode_644(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o644));
}

#[cfg(not(unix))]
fn set_mode_644(_path: &Path) {}

fn shell_name(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => "bash",
        Shell::Zsh => "zsh",
        Shell::Fish => "fish",
        _ => "shell",
    }
}

/// `lgs completions install`.
pub(crate) fn cmd_install(shell: Option<Shell>, dry_run: bool) -> DynResult<()> {
    let shell = match shell.or_else(detect_shell) {
        Some(shell) => shell,
        None => bail!(
            "could not tell your shell from $SHELL; pass `--shell bash`, `--shell zsh` or \
             `--shell fish`"
        ),
    };
    let env = Env::from_process()
        .context("$HOME is not set")?
        .with_zsh_fpath();
    let plan = install_plan(shell, &env)?;
    if dry_run {
        println!(
            "dry-run: would install {} completions (no changes made)",
            shell_name(shell)
        );
        for f in &plan.files {
            println!("  write {}", f.display());
        }
        if let Some((rc, block)) = &plan.rc {
            println!("  add to {}:", rc.display());
            for line in block.lines() {
                println!("    {line}");
            }
        }
        return Ok(());
    }
    let changed = apply(shell, &plan)?;
    // Later interactive runs keep exactly these files current.
    write_record(&env, shell, &plan.files);
    let what = if changed {
        "installed"
    } else {
        "already installed"
    };
    println!("{} completions {what}:", shell_name(shell));
    for f in &plan.files {
        println!("  {}", f.display());
    }
    if let Some((rc, _)) = &plan.rc {
        println!("  (loaded from {})", rc.display());
    }
    println!("Open a new terminal, then type `lgs ` and press Tab.");
    Ok(())
}

/// Called on every run: keep completions installed and current for an
/// interactive user, without ever failing the command. `quiet` (`-q` or
/// `LOGOS_SCAFFOLD_QUIET`) still installs, but says nothing.
pub(crate) fn auto_install(quiet: bool) {
    if !auto_install_wanted() {
        return;
    }
    let (Some(shell), Some(env)) = (detect_shell(), Env::from_process()) else {
        return;
    };
    let quiet = quiet || !crate::process::command_echo_enabled();
    // Steady state: the record names the installed files (or that there is
    // no automatic place); one small file plus a stamp per file to read, no
    // `zsh` subprocess.
    match read_record(&env, shell) {
        Some(files) if files.is_empty() => {
            hint_once(shell, &env, quiet);
            return;
        }
        Some(files) => {
            if up_to_date(&files) {
                return;
            }
            // Same files, older scaffold: refresh them in place.
            let plan = Plan { files, rc: None };
            if plan.files.iter().all(|f| ours_or_absent(f)) {
                let _ = apply(shell, &plan);
            }
            return;
        }
        None => {}
    }
    let env = if shell == Shell::Zsh {
        env.with_zsh_fpath()
    } else {
        env
    };
    match auto_plan(shell, &env) {
        Some(plan) => {
            let fresh = plan.files.iter().all(|f| !f.exists());
            if plan.files.iter().all(|f| ours_or_absent(f)) && apply(shell, &plan).is_ok() {
                write_record(&env, shell, &plan.files);
                if fresh && !quiet {
                    eprintln!(
                        "lgs: enabled Tab completion for {} ({}); it works in new terminals. \
                         Opt out with {NO_AUTO_ENV}=1.",
                        shell_name(shell),
                        plan.files[0].display()
                    );
                }
            }
        }
        None => {
            write_record(&env, shell, &[]);
            hint_once(shell, &env, quiet);
        }
    }
}

fn auto_install_wanted() -> bool {
    let off = |var: &str| std::env::var_os(var).is_some_and(|v| !v.is_empty() && v != "0");
    !off(NO_AUTO_ENV) && !off("CI") && io::stdin().is_terminal() && io::stderr().is_terminal()
}

/// A shell with no automatic place needs `lgs completions install`; say so
/// once, not on every run. In quiet mode say nothing and leave the hint for a
/// later, non-quiet run.
fn hint_once(shell: Shell, env: &Env, quiet: bool) {
    let marker = env.cache.join("completions-hint-shown");
    if quiet || marker.exists() {
        return;
    }
    let _ = fs::create_dir_all(&env.cache);
    if fs::write(&marker, b"").is_ok() {
        eprintln!(
            "lgs: for Tab completion in {}, run `lgs completions install` once.",
            shell_name(shell)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_in(home: &Path) -> Env {
        Env {
            home: home.to_path_buf(),
            bash_dir: home.join(".local/share/bash-completion/completions"),
            xdg_config: home.join(".config"),
            cache: home.join(".cache/logos-scaffold"),
            omz: home.join(".oh-my-zsh"),
            zsh_fpath: Vec::new(),
        }
    }

    #[test]
    fn scripts_cover_both_names_and_carry_the_version() {
        let bash = script(Shell::Bash).unwrap();
        assert!(bash.contains("complete -F _lgs -o bashdefault -o default logos-scaffold"));
        let zsh = script(Shell::Zsh).unwrap();
        assert!(
            zsh.starts_with("#compdef lgs logos-scaffold\n"),
            "{}",
            &zsh[..80]
        );
        let fish = script(Shell::Fish).unwrap();
        assert!(fish.contains("complete -c lgs "));
        assert!(fish.contains("complete -c logos-scaffold "));
        for s in [&bash, &zsh, &fish] {
            assert_eq!(s.lines().nth(1), Some(version_stamp().as_str()));
        }
    }

    #[test]
    fn bash_and_fish_install_into_their_auto_loaded_user_dirs() {
        let home = tempfile::tempdir().unwrap();
        let env = env_in(home.path());
        let bash = auto_plan(Shell::Bash, &env).unwrap();
        assert_eq!(
            bash.files,
            vec![
                home.path()
                    .join(".local/share/bash-completion/completions/lgs"),
                home.path()
                    .join(".local/share/bash-completion/completions/logos-scaffold"),
            ]
        );
        assert!(bash.rc.is_none());
        let fish = auto_plan(Shell::Fish, &env).unwrap();
        assert_eq!(
            fish.files[0],
            home.path().join(".config/fish/completions/lgs.fish")
        );
    }

    /// The automatic route only writes under $HOME, even where a shared
    /// directory is writable (root, Homebrew); `install` may use that one.
    #[test]
    fn zsh_auto_stays_under_home_and_install_may_use_a_shared_dir() {
        let home = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        let mut env = env_in(home.path());
        assert!(auto_plan(Shell::Zsh, &env).is_none());

        let in_home = home.path().join("my-functions");
        fs::create_dir_all(&in_home).unwrap();
        env.zsh_fpath = vec![
            shared.path().to_path_buf(),
            home.path().join("missing"),
            in_home.clone(),
        ];
        assert_eq!(
            auto_plan(Shell::Zsh, &env).unwrap().files,
            vec![in_home.join("_lgs")],
            "a writable directory outside $HOME is skipped"
        );

        env.zsh_fpath = vec![shared.path().to_path_buf()];
        assert!(auto_plan(Shell::Zsh, &env).is_none());
        let plan = install_plan(Shell::Zsh, &env).unwrap();
        assert_eq!(plan.files, vec![shared.path().join("_lgs")]);
        assert!(plan.rc.is_none());
        assert!(
            fs::read_dir(shared.path()).unwrap().next().is_none(),
            "choosing a directory writes nothing into it"
        );

        env.zsh_fpath.clear();
        let plan = install_plan(Shell::Zsh, &env).unwrap();
        assert_eq!(plan.files, vec![home.path().join(".zfunc/_lgs")]);
        let (rc, block) = plan.rc.unwrap();
        assert_eq!(rc, home.path().join(".zshrc"));
        assert!(block.starts_with("fpath=(~/.zfunc $fpath)"));

        // oh-my-zsh installed under $HOME wins; one installed system-wide is
        // not an automatic target.
        fs::create_dir_all(&env.omz).unwrap();
        fs::write(env.omz.join("oh-my-zsh.sh"), "").unwrap();
        assert_eq!(
            auto_plan(Shell::Zsh, &env).unwrap().files,
            vec![env.omz.join("completions/_lgs")]
        );
        env.omz = shared.path().to_path_buf();
        fs::write(env.omz.join("oh-my-zsh.sh"), "").unwrap();
        assert!(auto_plan(Shell::Zsh, &env).is_none());
    }

    /// bash-completion's own override wins, as bash-completion resolves it.
    #[test]
    fn bash_follows_bash_completion_user_dir_but_only_under_home_automatically() {
        let home = tempfile::tempdir().unwrap();
        let mut env = env_in(home.path());
        env.bash_dir = home.path().join("bc/completions");
        assert_eq!(
            auto_plan(Shell::Bash, &env).unwrap().files[0],
            home.path().join("bc/completions/lgs")
        );
        env.bash_dir = PathBuf::from("/etc/somewhere/completions");
        assert!(auto_plan(Shell::Bash, &env).is_none());
        assert_eq!(
            install_plan(Shell::Bash, &env).unwrap().files[0],
            PathBuf::from("/etc/somewhere/completions/lgs")
        );
    }

    /// The record makes the steady state cheap and keeps files `install` put
    /// anywhere (here: ~/.zfunc) current after an upgrade.
    #[test]
    fn the_record_is_versioned_and_lists_installed_files() {
        let home = tempfile::tempdir().unwrap();
        let env = env_in(home.path());
        assert_eq!(read_record(&env, Shell::Zsh), None);
        let file = home.path().join(".zfunc/_lgs");
        write_record(&env, Shell::Zsh, std::slice::from_ref(&file));
        assert_eq!(read_record(&env, Shell::Zsh), Some(vec![file.clone()]));
        write_record(&env, Shell::Fish, &[]);
        assert_eq!(read_record(&env, Shell::Fish), Some(vec![]));

        fs::write(env.record_path(Shell::Zsh), "0.0.1\n/x\n").unwrap();
        assert_eq!(
            read_record(&env, Shell::Zsh),
            None,
            "older version: resolve again"
        );
    }

    #[test]
    fn the_hint_is_shown_once_and_never_in_quiet_mode() {
        let home = tempfile::tempdir().unwrap();
        let env = env_in(home.path());
        let marker = env.cache.join("completions-hint-shown");
        hint_once(Shell::Zsh, &env, true);
        assert!(!marker.exists(), "quiet: no hint, and none used up");
        hint_once(Shell::Zsh, &env, false);
        assert!(marker.exists());
    }

    #[test]
    fn apply_is_idempotent_refreshes_old_versions_and_spares_foreign_files() {
        let home = tempfile::tempdir().unwrap();
        let env = env_in(home.path());
        let plan = auto_plan(Shell::Fish, &env).unwrap();
        assert!(apply(Shell::Fish, &plan).unwrap());
        assert!(up_to_date(&plan.files));
        assert!(
            !apply(Shell::Fish, &plan).unwrap(),
            "second apply changes nothing"
        );

        // An older scaffold's script is refreshed.
        fs::write(&plan.files[0], format!("# x\n# {STAMP} 0.0.1\nold\n")).unwrap();
        assert!(!up_to_date(&plan.files));
        assert!(apply(Shell::Fish, &plan).unwrap());
        assert!(up_to_date(&plan.files));

        // A file someone else wrote is left alone.
        fs::write(&plan.files[1], "complete -c logos-scaffold -f\n").unwrap();
        assert!(apply(Shell::Fish, &plan).is_err());
        assert_eq!(
            fs::read_to_string(&plan.files[1]).unwrap(),
            "complete -c logos-scaffold -f\n"
        );
    }

    #[test]
    fn the_rc_block_is_added_once() {
        let home = tempfile::tempdir().unwrap();
        let rc = home.path().join(".zshrc");
        fs::write(&rc, "export A=1").unwrap();
        let plan = Plan {
            files: vec![home.path().join(".zfunc/_lgs")],
            rc: Some((rc.clone(), "fpath=(~/.zfunc $fpath)\n".to_string())),
        };
        apply(Shell::Zsh, &plan).unwrap();
        apply(Shell::Zsh, &plan).unwrap();
        let text = fs::read_to_string(&rc).unwrap();
        assert!(text.starts_with("export A=1\n"));
        assert_eq!(text.matches(RC_BEGIN).count(), 1, "{text}");
    }
}
