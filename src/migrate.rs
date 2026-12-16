//! In-place migration of `scaffold.toml` to the current schema.
//!
//! `commands/init.rs` is the only caller. The migrator mutates a parsed
//! `toml_edit::DocumentMut` so user comments, key ordering, and unrelated
//! sections survive.
//!
//! Scaffold supports one release stack at a time (LEZ, spel, basecamp and its
//! `lgpm`, pinned together in `crate::constants`), and the schema version
//! moves with the stack. So migrating is also how a project moves onto the
//! current stack: every pin that names a scaffold default source is rewritten
//! to the current default. Pins on another source (a fork) are deliberate and
//! left alone, with a hint, as are module flakes a project captured itself.
//!
//! Only the previous schema (0.2.0) is migrated. Anything older predates the
//! `[repos.*]` / `[modules.*]` layout and is refused with a pointer to the
//! last scaffold release that migrates it.

use anyhow::{anyhow, bail};
use toml_edit::{value, DocumentMut, Item};

use crate::constants::{
    BASECAMP_DEPENDENCIES, BASECAMP_SOURCE, DEFAULT_BASECAMP_PIN, DEFAULT_BASECAMP_RELEASE,
    DEFAULT_LEZ, DEFAULT_LGPM_PIN, DEFAULT_SPEL, FRAMEWORK_KIND_DEFAULT, FRAMEWORK_KIND_SPEL,
    LEZ_SOURCE, LGPM_SOURCE, SCAFFOLD_TOML_SCHEMA_VERSION, SPEL_SOURCE,
};
use crate::DynResult;

/// The schema this module migrates from.
pub(crate) const PREVIOUS_SCHEMA_VERSION: &str = "0.2.0";

#[derive(Debug, Default)]
pub(crate) struct MigrationReport {
    /// One line per change, for `init` to print.
    pub(crate) changes: Vec<String>,
    /// Something the migrator deliberately left for the user.
    pub(crate) hand_edit_hint: Option<String>,
}

/// Bring `doc` to [`SCAFFOLD_TOML_SCHEMA_VERSION`]. A file already at the
/// current schema is returned untouched (empty report).
pub(crate) fn migrate_to_current(doc: &mut DocumentMut) -> DynResult<MigrationReport> {
    let mut report = MigrationReport::default();
    let version = doc
        .get("scaffold")
        .and_then(Item::as_table)
        .and_then(|t| t.get("version"))
        .and_then(Item::as_str)
        .unwrap_or("")
        .to_string();
    if version == SCAFFOLD_TOML_SCHEMA_VERSION {
        return Ok(report);
    }
    if version != PREVIOUS_SCHEMA_VERSION {
        bail!(
            "scaffold.toml has schema {:?}, which this scaffold no longer migrates (it migrates \
             {PREVIOUS_SCHEMA_VERSION} only). Migrate it with logos-scaffold 0.5.x first \
             (`cargo install logos-scaffold --version 0.5.0`, then `lgs init`), or create a \
             fresh project with `lgs new`.",
            if version.is_empty() {
                "<unset>"
            } else {
                &version
            }
        );
    }

    let framework_kind = doc
        .get("framework")
        .and_then(|f| f.get("kind"))
        .and_then(Item::as_str)
        .unwrap_or(FRAMEWORK_KIND_DEFAULT)
        .to_string();
    if framework_kind != FRAMEWORK_KIND_DEFAULT && framework_kind != FRAMEWORK_KIND_SPEL {
        bail!(
            "scaffold.toml has [framework].kind = {framework_kind:?}. That template \
             (`lez-framework`) was retired and its projects do not build against LEZ {}: port \
             the program to a `--template spel` project (`lgs new <name> --template spel`).",
            DEFAULT_LEZ.tag
        );
    }

    doc["scaffold"]["version"] = value(SCAFFOLD_TOML_SCHEMA_VERSION);
    report.changes.push(format!(
        "bumped [scaffold].version: {PREVIOUS_SCHEMA_VERSION:?} -> {SCAFFOLD_TOML_SCHEMA_VERSION:?}"
    ));

    if doc.as_table_mut().remove("circuits").is_some() {
        report.changes.push(format!(
            "removed [circuits] (LEZ {} downloads its own circuits at build time)",
            DEFAULT_LEZ.tag
        ));
    }
    if let Some(framework) = doc.get_mut("framework").and_then(Item::as_table_mut) {
        let had_idl = framework.remove("idl").is_some();
        let had_version = framework.remove("version").is_some();
        if had_idl || had_version {
            report.changes.push(
                "removed [framework].version and [framework.idl] (no longer read: spel \
                 projects name their IDL in spel.toml)"
                    .to_string(),
            );
        }
    }

    let mut forks = Vec::new();
    for (name, default_source, default_pin, label) in [
        (
            "lez",
            LEZ_SOURCE,
            DEFAULT_LEZ.sha,
            format!("LEZ {}", DEFAULT_LEZ.tag),
        ),
        (
            "spel",
            SPEL_SOURCE,
            DEFAULT_SPEL.sha,
            format!("spel {}", DEFAULT_SPEL.tag),
        ),
        (
            "basecamp",
            BASECAMP_SOURCE,
            DEFAULT_BASECAMP_PIN,
            format!("basecamp {DEFAULT_BASECAMP_RELEASE}"),
        ),
        (
            "lgpm",
            LGPM_SOURCE,
            DEFAULT_LGPM_PIN,
            format!("basecamp {DEFAULT_BASECAMP_RELEASE}'s lgpm"),
        ),
    ] {
        let Some(repo) = doc
            .get_mut("repos")
            .and_then(Item::as_table_mut)
            .and_then(|r| r.get_mut(name))
            .and_then(Item::as_table_like_mut)
        else {
            continue;
        };
        let source = repo
            .get("source")
            .and_then(Item::as_str)
            .unwrap_or_default()
            .to_string();
        let pin = repo
            .get("pin")
            .and_then(Item::as_str)
            .unwrap_or_default()
            .to_string();
        if source != default_source {
            forks.push(format!("[repos.{name}] ({source} @ {pin})"));
            continue;
        }
        if pin != default_pin {
            repo.insert("pin", value(default_pin));
            report.changes.push(format!(
                "[repos.{name}].pin: {pin} -> {default_pin} ({label})"
            ));
        }
    }

    if let Some(modules) = doc.get_mut("modules").and_then(Item::as_table_like_mut) {
        for (name, default_flake) in BASECAMP_DEPENDENCIES {
            let Some(entry) = modules.get_mut(name).and_then(Item::as_table_like_mut) else {
                continue;
            };
            let is_dependency = entry.get("role").and_then(Item::as_str) == Some("dependency");
            let flake = entry
                .get("flake")
                .and_then(Item::as_str)
                .unwrap_or_default()
                .to_string();
            // Only a scaffold-captured companion (a `github:logos-co/...` ref
            // of the same repo) moves; a project's own fork stays.
            let same_repo = flake_repo(&flake) == flake_repo(default_flake);
            if is_dependency && same_repo && flake != *default_flake {
                entry.insert("flake", value(*default_flake));
                report.changes.push(format!(
                    "[modules.{name}].flake: {flake} -> {default_flake}"
                ));
            }
        }
    }

    if !forks.is_empty() {
        report.hand_edit_hint = Some(format!(
            "left on their own source: {}. Scaffold supports only LEZ {}, spel {} and basecamp \
             {DEFAULT_BASECAMP_RELEASE}; move those pins to revisions built on that stack.",
            forks.join(", "),
            DEFAULT_LEZ.tag,
            DEFAULT_SPEL.tag,
        ));
    }

    // The result must parse: anything still wrong is a bug here, not the
    // user's, so say so rather than writing a file `load_project` rejects.
    crate::config::parse_config(&doc.to_string())
        .map_err(|err| anyhow!("internal error: migrated scaffold.toml does not parse: {err:#}"))?;
    Ok(report)
}

/// `github:owner/repo` of a `github:owner/repo/<rev>#attr` flake ref.
fn flake_repo(flake: &str) -> Option<String> {
    let rest = flake.strip_prefix("github:")?;
    let rest = rest.split('#').next()?;
    let mut parts = rest.split('/');
    Some(format!("{}/{}", parts.next()?, parts.next()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v0_2_0() -> String {
        format!(
            r#"# my project
[scaffold]
version = "0.2.0"

[repos.lez]
source = "{LEZ_SOURCE}"
pin = "47eba256479f6f785acbd138834340703cd03401"

[repos.spel]
source = "{SPEL_SOURCE}"
pin = "4107dcb14ec0eb64e9e80a9691a3df0b9acd3c2b"

[repos.basecamp]
source = "{BASECAMP_SOURCE}"
pin = "bbe5da0e038ef19095690f4164a8ddaab0915821"
attr = "app"

[repos.lgpm]
source = "{LGPM_SOURCE}"
pin = "d3af2972f51d9c542537d80d60ad8d20282ddcd1"
attr = "cli"

[wallet]
home_dir = ".scaffold/wallet"

[framework]
kind = "default"
version = "0.1.0"

[framework.idl]
spec = "lssa-idl/0.1.0"
path = "idl"

[localnet]
port = 3071 # my port
risc0_dev_mode = true

[circuits]
version = "0.4.2"

[modules.delivery_module]
flake = "github:logos-co/logos-delivery-module/f8ad93e9dad006641c5b26e2626fc43b2756853c#lgx"
role = "dependency"

[modules.mine]
flake = "path:./mine#lgx"
role = "project"
"#
        )
    }

    #[test]
    fn migrates_0_2_0_onto_the_current_stack_and_keeps_user_settings() {
        let mut doc: DocumentMut = v0_2_0().parse().unwrap();
        let report = migrate_to_current(&mut doc).unwrap();
        let text = doc.to_string();
        let cfg = crate::config::parse_config(&text).unwrap();
        assert_eq!(cfg.version, SCAFFOLD_TOML_SCHEMA_VERSION);
        assert_eq!(cfg.lez.pin, DEFAULT_LEZ.sha);
        assert_eq!(cfg.spel.pin, DEFAULT_SPEL.sha);
        assert_eq!(cfg.basecamp_repo.unwrap().pin, DEFAULT_BASECAMP_PIN);
        assert_eq!(cfg.lgpm_repo.unwrap().pin, DEFAULT_LGPM_PIN);
        assert_eq!(cfg.localnet.port, 3071);
        assert_eq!(
            cfg.modules["delivery_module"].flake,
            BASECAMP_DEPENDENCIES[0].1
        );
        assert_eq!(cfg.modules["mine"].flake, "path:./mine#lgx");
        assert!(!text.contains("[circuits]"), "{text}");
        assert!(!text.contains("[framework.idl]"), "{text}");
        assert!(text.contains("# my port"), "comments survive: {text}");
        assert!(report.hand_edit_hint.is_none());
        assert!(report.changes.len() >= 7, "{:?}", report.changes);

        // Idempotent.
        assert!(migrate_to_current(&mut doc).unwrap().changes.is_empty());
    }

    #[test]
    fn forks_keep_their_pin_and_get_a_hint() {
        let text = v0_2_0().replacen(
            &format!("source = \"{LEZ_SOURCE}\""),
            "source = \"https://github.com/me/lez.git\"",
            1,
        );
        let mut doc: DocumentMut = text.parse().unwrap();
        let report = migrate_to_current(&mut doc).unwrap();
        let cfg = crate::config::parse_config(&doc.to_string()).unwrap();
        assert_eq!(cfg.lez.pin, "47eba256479f6f785acbd138834340703cd03401");
        assert!(report.hand_edit_hint.unwrap().contains("[repos.lez]"));
    }

    #[test]
    fn refuses_schemas_older_than_the_previous_one_and_retired_templates() {
        let mut doc: DocumentMut = "[scaffold]\nversion = \"0.1.0\"\n".parse().unwrap();
        let err = migrate_to_current(&mut doc).unwrap_err().to_string();
        assert!(err.contains("0.5.x"), "{err}");

        let text = v0_2_0().replace("kind = \"default\"", "kind = \"lez-framework\"");
        let mut doc: DocumentMut = text.parse().unwrap();
        let err = migrate_to_current(&mut doc).unwrap_err().to_string();
        assert!(err.contains("--template spel"), "{err}");
    }

    #[test]
    fn flake_repo_strips_rev_and_attr() {
        assert_eq!(
            flake_repo("github:logos-co/logos-delivery-module/abc#lgx").as_deref(),
            Some("logos-co/logos-delivery-module")
        );
        assert_eq!(flake_repo("path:./x#lgx"), None);
    }
}
