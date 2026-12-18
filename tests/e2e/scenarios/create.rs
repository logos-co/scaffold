//! `.dogfooding/features/project-creation.md`

use std::fs;

use crate::fixtures;
use crate::harness::{check, tail, Ctx, Project, Restore, R};
use crate::scenarios::{files_under, ls, stack, toml_section, toml_value};

/// An LEZ commit older than the default pin (the v0.2.3 release line).
const OLDER_LEZ_PIN: &str = "43b66b15928ddd30a1ed71a176139c98ac6c2ca6";

/// CREATE-001 — Create a default-template project
pub fn default_project(cx: &Ctx) -> R {
    let (p, out) = fixtures::main_created(cx, true)?;
    out.has(&p.root.to_string_lossy())?
        .has("Pinned lez:")?
        .has("Cache root:")?;
    let toml = p.toml();
    for header in [
        "[scaffold]",
        "[repos.lez]",
        "[repos.spel]",
        "[repos.basecamp]",
        "[repos.lgpm]",
        "[wallet]",
        "[framework]",
        "[localnet]",
    ] {
        check!(
            toml.lines().any(|l| l.trim() == header),
            "scaffold.toml has no {header}"
        );
    }
    check!(
        !toml.lines().any(|l| l.trim() == "[circuits]"),
        "scaffold.toml still has a [circuits] table"
    );
    check!(
        toml_value(&toml_section(&toml, "[scaffold]"), "version").as_deref() == Some("0.3.0"),
        "scaffold.toml is not schema 0.3.0"
    );
    check!(
        toml_value(&toml_section(&toml, "[framework]"), "kind").as_deref() == Some("default"),
        "[framework] kind is not \"default\""
    );
    for (repo, sha) in [
        ("[repos.lez]", stack::LEZ_SHA),
        ("[repos.spel]", stack::SPEL_SHA),
    ] {
        let section = toml_section(&toml, repo);
        check!(
            toml_value(&section, "pin").as_deref() == Some(sha),
            "{repo} is not pinned to the release stack's {sha}: {section}"
        );
        check!(
            toml_value(&section, "path").is_none(),
            "{repo} has a `path` in a non-vendored project"
        );
    }
    check!(
        toml_value(&toml_section(&toml, "[wallet]"), "home_dir").is_some(),
        "[wallet] has no home_dir"
    );
    check!(
        !toml.lines().any(|l| l.trim_start().starts_with("binary")),
        "scaffold.toml has a wallet `binary` field"
    );

    // Step 3: LEZ's seven runners, LEZ deps at the pin, exact risc0, LEZ's toolchain.
    let runners: Vec<String> = ls(&p.path("src/bin"))
        .into_iter()
        .filter(|f| f.starts_with("run_hello_world") && f.ends_with(".rs"))
        .collect();
    check!(
        runners.len() == 7,
        "src/bin should hold LEZ's seven run_hello_world*.rs runners: {runners:?}"
    );
    let cargo = p.read("Cargo.toml");
    let lez_deps: Vec<&str> = cargo
        .lines()
        .filter(|l| l.contains("logos-execution-zone"))
        .collect();
    check!(
        !lez_deps.is_empty() && lez_deps.iter().all(|l| l.contains(stack::LEZ_SHA)),
        "every LEZ git dependency must carry rev {}: {lez_deps:?}",
        stack::LEZ_SHA
    );
    let zkvm = cargo
        .lines()
        .find(|l| l.trim_start().starts_with("risc0-zkvm"))
        .unwrap_or("");
    check!(
        zkvm.contains(&format!("\"={}\"", stack::RISC0)),
        "Cargo.toml does not pin risc0-zkvm to ={}: {zkvm:?}",
        stack::RISC0
    );
    let toolchain = p.read("rust-toolchain.toml");
    check!(
        toolchain.contains(&format!("channel = \"{}\"", stack::TOOLCHAIN)),
        "rust-toolchain.toml is not channel {}: {toolchain}",
        stack::TOOLCHAIN
    );
    let config = p.read(".cargo/config.toml");
    check!(
        config.contains("HOST_CC") && config.contains("HOST_CXX"),
        ".cargo/config.toml does not set HOST_CC/HOST_CXX: {config}"
    );
    Ok(())
}

/// CREATE-003 — Template selection and the create alias
pub fn templates_and_alias(cx: &Ctx) -> R {
    // Step 1: `create` produces the same project as `new`.
    let (by_new, out) = fixtures::create(cx, "tmpl-new", &[]);
    out.ok()?;
    let by_create = Project {
        root: cx.work.join("tmpl-create"),
    };
    let _ = fs::remove_dir_all(&by_create.root);
    cx.lgs(&cx.work, &["create", "tmpl-create"])
        .timeout(900)
        .run()
        .ok()?;
    let a = files_under(&by_new.root, &[".scaffold", "target"]);
    let b = files_under(&by_create.root, &[".scaffold", "target"]);
    check!(
        a == b && !a.is_empty(),
        "`create` and `new` produced different file sets: only new {:?}, only create {:?}",
        a.difference(&b).collect::<Vec<_>>(),
        b.difference(&a).collect::<Vec<_>>()
    );

    // Steps 2 and 3: an unknown template, the retired `lez-framework`
    // included, is an error, not a silent default, and creates nothing.
    for (dir, template) in [
        ("tmpl-invalid", "nonexistent-template"),
        ("tmpl-lez-alias", "lez-framework"),
    ] {
        let bad = cx
            .lgs(&cx.work, &["new", dir, "--template", template])
            .run();
        bad.fails()?.has("`default`")?.has("`spel`")?;
        check!(
            !cx.work.join(dir).exists(),
            "`--template {template}` was rejected but still created {dir}/"
        );
    }
    cx.discard(&["tmpl-new", "tmpl-create"]);
    Ok(())
}

fn git_head(cx: &Ctx, dir: &std::path::Path) -> String {
    cx.cmd(dir, "git", &["rev-parse", "HEAD"])
        .run()
        .stdout
        .trim()
        .to_string()
}

/// CREATE-004 — Vendor dependencies into the project
pub fn vendor_deps(cx: &Ctx) -> R {
    let (p, out) = fixtures::create(cx, "vendor", &["--vendor-deps"]);
    out.ok()?;
    let lez = toml_section(&p.toml(), "[repos.lez]");
    check!(
        toml_value(&lez, "path").as_deref() == Some(".scaffold/repos/lez"),
        "[repos.lez].path is not the relative vendored path: {lez}"
    );
    let head = git_head(cx, &p.path(".scaffold/repos/lez"));
    check!(
        Some(head.as_str()) == toml_value(&lez, "pin").as_deref(),
        "vendored LEZ HEAD {head} is not the recorded pin"
    );

    // Step 2 reuses the spel CLI SPEL-001 builds. If that failed, this step
    // never ran: blocked, not passed.
    fixtures::spel_created(cx, false)?;
    let sp = Project {
        root: cx.work.join("vendor-spel"),
    };
    let _ = fs::remove_dir_all(&sp.root);
    let out = cx
        .lgs(
            &cx.work,
            &["new", "vendor-spel", "--template", "spel", "--vendor-deps"],
        )
        .timeout(fixtures::BUILD_TIMEOUT)
        .run();
    out.ok()?.lacks("already exists")?;
    let spel = toml_section(&sp.toml(), "[repos.spel]");
    check!(
        toml_value(&spel, "path").as_deref() == Some(".scaffold/repos/spel"),
        "[repos.spel].path is not the relative vendored path: {spel}"
    );
    let head = git_head(cx, &sp.path(".scaffold/repos/spel"));
    check!(
        Some(head.as_str()) == toml_value(&spel, "pin").as_deref(),
        "vendored spel HEAD {head} is not the recorded pin"
    );
    cx.discard(&["vendor", "vendor-spel"]);
    Ok(())
}

/// CREATE-005 — Cache checkouts are isolated by cache root, pin and LEZ source
pub fn cache_isolation(cx: &Ctx) -> R {
    const ENV: &str = "LOGOS_SCAFFOLD_CACHE_ROOT";
    let custom = cx.empty_dir("custom-cache");
    let custom_s = custom.to_string_lossy().into_owned();
    let lez_root = custom.join("repos/lez");
    let new = |name: &str, extra: &[&str]| {
        let _ = fs::remove_dir_all(cx.work.join(name));
        let mut args = vec!["new", name, "--cache-root", custom_s.as_str()];
        args.extend_from_slice(extra);
        cx.lgs(&cx.work, &args).env_remove(ENV).timeout(900).run()
    };

    // Step 1: the flag is honoured and recorded.
    new("cache-a", &[]).ok()?.has(&custom_s)?;
    let a = Project {
        root: cx.work.join("cache-a"),
    };
    check!(
        toml_value(&toml_section(&a.toml(), "[scaffold]"), "cache_root").as_deref()
            == Some(custom_s.as_str()),
        "scaffold.toml does not record cache_root = {custom_s}"
    );
    let pin = toml_value(&toml_section(&a.toml(), "[repos.lez]"), "pin").unwrap_or_default();
    let first = lez_root.join(&pin);
    check!(
        first.join(".git").exists(),
        "no checkout at {}",
        first.display()
    );
    let first_head = git_head(cx, &first);

    // Step 2: another pin gets its own checkout. Only the clone matters.
    new("cache-b", &[]).ok()?;
    let b = Project {
        root: cx.work.join("cache-b"),
    };
    fs::write(
        b.path("scaffold.toml"),
        b.toml().replace(&pin, OLDER_LEZ_PIN),
    )
    .expect("write scaffold.toml");
    let second = lez_root.join(OLDER_LEZ_PIN);
    // Without `cargo`, `setup` checks the pin out and stops at its first build.
    let setup = cx
        .lgs(&b.root, &["setup"])
        .env_remove(ENV)
        .env("PATH", crate::harness::path_without("cargo"))
        .timeout(900)
        .run();
    check!(
        git_head(cx, &second) == OLDER_LEZ_PIN,
        "`setup` did not check the older pin out into {}:\n{}",
        second.display(),
        tail(&setup.all(), 1200)
    );

    // Step 3: a non-default LEZ source gets `<pin>-src-<hash>`.
    let src = cx.work.join("lez-src");
    let _ = fs::remove_dir_all(&src);
    cx.cmd(
        &cx.work,
        "git",
        &[
            "clone",
            "-q",
            &first.to_string_lossy(),
            &src.to_string_lossy(),
        ],
    )
    .timeout(600)
    .run()
    .ok()?;
    new("cache-src", &["--lez-path", &src.to_string_lossy()]).ok()?;
    let pins = cx
        .lgs(
            &cx.work,
            &[
                "-q",
                "test-node",
                "pins",
                "--project",
                "cache-src",
                "--json",
            ],
        )
        .env_remove(ENV)
        .run()
        .json()?;
    let checkout = pins["lez_checkout"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    check!(
        checkout.starts_with(&format!("{}-src-", first.display()))
            && pins["checkout_ownership"] == "managed_cache",
        "a non-default LEZ source did not get a managed `<pin>-src-<hash>` checkout: {pins}"
    );
    check!(
        std::path::Path::new(&checkout).join(".git").exists(),
        "{checkout} was not cloned"
    );

    // Step 4: three checkouts, each at its own commit; the first never moved.
    let dirs = ls(&lez_root);
    check!(
        dirs.len() == 3,
        "expected three checkouts under {}: {dirs:?}",
        lez_root.display()
    );
    check!(
        git_head(cx, &first) == first_head,
        "the first checkout's HEAD moved"
    );
    cx.lgs(&a.root, &["doctor"])
        .env_remove(ENV)
        .timeout(300)
        .run()
        .has("(from scaffold.toml [scaffold].cache_root)")?;

    // Step 5: a source that does not exist is named in the error.
    let bad = new("cache-bad", &["--lez-path", "/does/not/exist"]);
    bad.fails()?.has("/does/not/exist")?;
    cx.discard(&["custom-cache", "cache-a", "cache-b", "cache-src", "lez-src"]);
    Ok(())
}

/// CREATE-007 — Adopt an existing directory with init
pub fn init_adopts(cx: &Ctx) -> R {
    let dir = cx.empty_dir("adopt");
    cx.lgs(&dir, &["init", "--dry-run"]).run().ok()?;
    check!(
        ls(&dir).is_empty(),
        "`init --dry-run` wrote files: {:?}",
        ls(&dir)
    );
    cx.lgs(&dir, &["init"]).run().ok()?;
    for rel in [
        "scaffold.toml",
        ".scaffold/state",
        ".scaffold/logs",
        "AGENTS.md",
        ".claude/skills",
        ".cursor/rules",
    ] {
        check!(dir.join(rel).exists(), "`init` did not create {rel}");
    }
    let toml = fs::read_to_string(dir.join("scaffold.toml")).unwrap_or_default();
    check!(
        toml_value(&toml_section(&toml, "[scaffold]"), "version").as_deref() == Some("0.3.0"),
        "`init` did not write a schema-0.3.0 scaffold.toml"
    );
    let ignore = fs::read_to_string(dir.join(".gitignore")).unwrap_or_default();
    check!(
        ignore.lines().any(|l| l.trim() == ".scaffold"),
        ".gitignore does not list .scaffold"
    );
    Ok(())
}

/// CREATE-008 — Migrate an old scaffold.toml with init
pub fn init_migrates(cx: &Ctx) -> R {
    let (main, _) = fixtures::main_created(cx, false)?;
    // Step 1, the fallback the scenario allows without scaffold 0.5.x: a copy
    // of a current project taken back to schema 0.2.0 (older LEZ pin, a
    // `[circuits]` table, older LEZ revs in Cargo.toml), plus a comment.
    let dir = cx.empty_dir("migrate");
    let toml_path = dir.join("scaffold.toml");
    for f in ["Cargo.toml", "rust-toolchain.toml"] {
        fs::copy(main.path(f), dir.join(f)).expect("copy project file");
    }
    let old = main
        .toml()
        .replacen("version = \"0.3.0\"", "version = \"0.2.0\"", 1)
        .replace(stack::LEZ_SHA, OLDER_LEZ_PIN)
        .replacen(
            "[repos.lez]\n",
            "# e2e: this comment must survive\n[repos.lez]\n",
            1,
        )
        + "\n[circuits]\nversion = \"0.3.1\"\n";
    check!(
        old.contains("\"0.2.0\"") && old.contains(OLDER_LEZ_PIN),
        "could not build the schema-0.2.0 fixture"
    );
    fs::write(&toml_path, &old).expect("write old scaffold.toml");
    let cargo = fs::read_to_string(dir.join("Cargo.toml"))
        .unwrap_or_default()
        .replace(stack::LEZ_SHA, OLDER_LEZ_PIN);
    fs::write(dir.join("Cargo.toml"), cargo).expect("write old Cargo.toml");

    // Step 2: everything but `init` refuses, in one line naming the schema
    // and the target stack, without JSON.
    let doctor = cx.lgs(&dir, &["doctor", "--json"]).run();
    doctor
        .fails()?
        .has("schema \"0.2.0\"")?
        .has("Run `logos-scaffold init`")?
        .has(stack::LEZ_TAG)?
        .has(stack::SPEL_TAG)?;
    check!(
        !doctor.stdout.trim_start().starts_with('{'),
        "doctor printed JSON for an old-schema project"
    );

    // Step 3: the dry run writes nothing, lists the changes and already warns
    // that the code is not migrated; then `init` migrates in place.
    let dry = cx.lgs(&dir, &["init", "--dry-run"]).run();
    dry.ok()?.has("  - ")?;
    check!(
        !dir.join("scaffold.toml.bak").exists()
            && fs::read_to_string(&toml_path).unwrap_or_default() == old,
        "`init --dry-run` wrote something"
    );
    check!(
        dry.lines_with("  ! ")
            .iter()
            .any(|l| l.contains(OLDER_LEZ_PIN)),
        "the dry run has no `!` line naming the old LEZ revision in Cargo.toml:\n{}",
        dry.all()
    );
    let init = cx.lgs(&dir, &["init"]).run();
    init.ok()?.has("  - ")?;
    check!(
        init.lines_with("  ! ")
            .iter()
            .any(|l| l.contains(OLDER_LEZ_PIN)),
        "`init` printed no `!` line naming the old LEZ revision in Cargo.toml:\n{}",
        init.all()
    );
    let new = fs::read_to_string(&toml_path).unwrap_or_default();
    check!(
        dir.join("scaffold.toml.bak").is_file(),
        "`init` wrote no scaffold.toml.bak"
    );
    check!(
        toml_value(&toml_section(&new, "[scaffold]"), "version").as_deref() == Some("0.3.0"),
        "version was not bumped to 0.3.0"
    );
    for (repo, sha) in [
        ("[repos.lez]", stack::LEZ_SHA),
        ("[repos.spel]", stack::SPEL_SHA),
    ] {
        check!(
            toml_value(&toml_section(&new, repo), "pin").as_deref() == Some(sha),
            "{repo} was not re-pinned to {sha}"
        );
    }
    check!(
        !new.lines().any(|l| l.trim() == "[circuits]"),
        "[circuits] survived the migration"
    );
    check!(
        new.contains("# e2e: this comment must survive"),
        "the comment was lost"
    );
    let doctor = cx.lgs(&dir, &["doctor", "--json"]).timeout(300).run();
    let v = doctor.json()?;
    let row = v["checks"]
        .as_array()
        .and_then(|c| {
            c.iter()
                .find(|r| r["name"] == "project code targets the LEZ pin")
        })
        .cloned()
        .unwrap_or_default();
    check!(
        row["status"] == "warn",
        "doctor's `project code targets the LEZ pin` row is not WARN after a migration: {row}"
    );

    // Step 4: a second init changes nothing.
    cx.lgs(&dir, &["init"]).run().ok()?;
    check!(
        fs::read_to_string(&toml_path).unwrap_or_default() == new,
        "a second `init` changed an already-current scaffold.toml"
    );

    // Step 5: anything older than 0.2.0 is refused with a way forward.
    let restore = Restore::of(&toml_path);
    fs::write(
        &toml_path,
        new.replacen("version = \"0.3.0\"", "version = \"0.1.0\"", 1),
    )
    .expect("write 0.1.0 scaffold.toml");
    let refused = cx.lgs(&dir, &["init"]).run();
    restore.restore();
    refused.fails()?.has("0.1.0")?;
    check!(
        refused.all().contains("0.5.x") || refused.all().contains("lgs new"),
        "refusing 0.1.0 names neither logos-scaffold 0.5.x nor `lgs new`: {}",
        refused.all()
    );
    cx.discard(&["migrate"]);
    Ok(())
}
