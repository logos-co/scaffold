//! `.dogfooding/features/spel-template.md`
//!
//! The spel guest builds only in Docker, so SPEL-002 and SPEL-005 are skipped
//! on a host without a running daemon.

use std::fs;

use crate::fixtures::{self, BUILD_TIMEOUT};
use crate::harness::{check, skip, Ctx, Project, R};
use crate::scenarios::{ls, stack, toml_section, toml_value};

/// The fixture's project name, so its crates are `spel_core`, `spel_program`.
const NAME: &str = "spel";

fn need_docker(cx: &Ctx) -> R {
    if !(cx.caps.docker && cx.caps.cargo_risczero) {
        skip!("the spel guest builds only in Docker: needs a running daemon and cargo-risczero");
    }
    Ok(())
}

/// The guest binary `spel.toml` names.
fn guest_binary(p: &Project) -> Option<std::path::PathBuf> {
    let text = p.read("spel.toml");
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == "binary").then(|| p.path(v.trim().trim_matches('"')))
        })
}

/// SPEL-001 — Create a spel project with pinned versions
pub fn create(cx: &Ctx) -> R {
    let (p, out) = fixtures::spel_created(cx, true)?;
    out.has(&format!("Pinned LEZ: {}", stack::LEZ_TAG))?
        .has(&format!("Pinned spel: {}", stack::SPEL_TAG))?
        .lacks("already exists")?;
    for rel in [
        "spel.toml".to_string(),
        "Makefile".to_string(),
        format!("{NAME}_core"),
        format!("{NAME}_program"),
        format!("guest/src/bin/{NAME}.rs"),
    ] {
        check!(p.path(&rel).exists(), "the spel project has no {rel}");
    }
    let manifest = p.read("guest/Cargo.toml");
    let dep = manifest
        .lines()
        .find(|l| l.trim_start().starts_with("lee_core"))
        .unwrap_or("");
    check!(
        dep.contains(&format!("tag = \"{}\"", stack::LEZ_TAG)) && !dep.contains("branch"),
        "the guest's lee_core is not LEZ at tag {}: {dep:?}",
        stack::LEZ_TAG
    );
    check!(
        toml_value(&toml_section(&p.toml(), "[framework]"), "kind").as_deref() == Some("spel"),
        "scaffold.toml's [framework] kind is not \"spel\""
    );
    Ok(())
}

/// SPEL-002 — Set up and build a spel project
pub fn setup_and_build(cx: &Ctx) -> R {
    need_docker(cx)?;
    let (p, _) = fixtures::spel_created(cx, false)?;
    cx.lgs(&p.root, &["setup"])
        .timeout(BUILD_TIMEOUT)
        .run()
        .ok()?;
    cx.localnet_up(&p)?;
    let doctor = cx
        .lgs(&p.root, &["doctor", "--json"])
        .timeout(300)
        .run()
        .json()?;
    check!(
        doctor["summary"]["fail"] == 0,
        "doctor reports FAIL rows in a spel project: {}",
        doctor["summary"]
    );
    cx.lgs(&p.root, &["build"])
        .timeout(BUILD_TIMEOUT)
        .run()
        .ok()?
        .has("make build")?;
    check!(
        ls(&p.root).iter().any(|f| f.ends_with("-idl.json")),
        "`build` left no <name>-idl.json at the project root"
    );
    let bin = guest_binary(&p);
    check!(
        bin.as_ref().is_some_and(|b| b.is_file()),
        "`build` left no guest at the `binary` path spel.toml names ({bin:?})"
    );
    // `--guest local` does not apply; the positional path works from outside.
    cx.lgs(
        &cx.work,
        &["build", "--guest", "local", &p.root.to_string_lossy()],
    )
    .timeout(BUILD_TIMEOUT)
    .run()
    .ok()?
    .has("--guest local does not apply to spel projects")?;
    Ok(())
}

/// SPEL-003 — Regenerate the IDL
pub fn idl(cx: &Ctx) -> R {
    let (p, _) = fixtures::spel_created(cx, false)?;
    let idl_files = || -> Vec<String> {
        ls(&p.root)
            .into_iter()
            .filter(|f| f.ends_with("-idl.json"))
            .collect()
    };
    // Step 1.
    let idl = cx
        .lgs(&p.root, &["build", "idl"])
        .timeout(BUILD_TIMEOUT)
        .run();
    idl.ok()?
        .has("Generating IDL via `make idl` (spel project)...")?
        .has(&format!("✅ {NAME}-idl.json"))?;
    // make's echoed recipe runs the cache's spel, not one on PATH.
    let cache = cx.cache.to_string_lossy().into_owned();
    check!(
        idl.lines_with("generate-idl")
            .iter()
            .any(|l| l.contains(&cache) && l.contains("/target/release/spel")),
        "the echoed `generate-idl` does not run the vendored spel under {cache}:\n{}",
        idl.all()
    );
    check!(
        idl_files().len() == 1,
        "expected one <name>-idl.json at the project root: {:?}",
        idl_files()
    );
    let file = p.path(&idl_files()[0]);
    let v: serde_json::Value =
        match serde_json::from_str(&fs::read_to_string(&file).unwrap_or_default()) {
            Ok(v) => v,
            Err(e) => crate::harness::fail!("{} is not valid JSON: {e}", file.display()),
        };
    check!(
        !v["messages"].is_null(),
        "the IDL has no `messages` key (IDL version 2): {}",
        file.display()
    );
    check!(
        !p.path("idl").exists(),
        "`build idl` created an idl/ directory in a spel project"
    );
    check!(
        !idl.stdout.lines().any(|l| l.starts_with('{')),
        "`build idl` printed the IDL to the terminal instead of the file"
    );
    // Step 2: from outside the project.
    let _ = fs::remove_file(&file);
    cx.lgs(&cx.work, &["build", "idl", &p.root.to_string_lossy()])
        .timeout(BUILD_TIMEOUT)
        .run()
        .ok()?;
    check!(
        file.is_file(),
        "`build idl <path>` from outside did not recreate the IDL"
    );
    // Step 3.
    cx.lgs(&p.root, &["build", "--guest", "docker", "idl"])
        .run()
        .fails()?
        .has("`--guest` applies to `logos-scaffold build`")?;
    // Step 4: a default-template project has no IDL to build.
    let (main, _) = fixtures::main_created(cx, false)?;
    cx.lgs(&main.root, &["build", "idl"])
        .run()
        .fails()?
        .has("only applies to `spel` projects")?
        .has("framework.kind = `default`")?;
    Ok(())
}

/// SPEL-005 — Deploy, send messages and inspect state through spel
pub fn deploy_and_invoke(cx: &Ctx) -> R {
    need_docker(cx)?;
    let (p, _) = fixtures::spel_created(cx, false)?;
    if !guest_binary(&p).is_some_and(|b| b.is_file()) {
        crate::harness::blocked!("the spel guest is not built (SPEL-002)");
    }
    cx.localnet_up(&p)?;
    // Deploys are paid by the default account (see Deploy).
    cx.lgs(&p.root, &["wallet", "topup"])
        .timeout(600)
        .run()
        .ok()?;
    // Step 1: spel records the address in spel.toml.
    let deploy = cx.lgs(&p.root, &["deploy"]).timeout(1800).run();
    deploy.ok()?.has("program_id:")?;
    let printed = super::deploy::printed_ids(&deploy);
    let recorded = p
        .read("spel.toml")
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == "address").then(|| v.trim().trim_matches('"').to_string())
        })
        .unwrap_or_default();
    check!(
        !recorded.is_empty() && printed.contains(&recorded),
        "spel.toml's address {recorded:?} is not the printed program_id {printed:?}"
    );
    // Steps 2-3: a labelled account sends a message, paid by the default.
    cx.lgs(
        &p.root,
        &[
            "wallet", "--", "account", "new", "public", "--label", "alice",
        ],
    )
    .run()
    .ok()?;
    let payer = format!("Public/{}", p.default_address().unwrap_or_default());
    let send = cx
        .lgs(
            &p.root,
            &[
                "spel",
                "--",
                "send",
                "--root",
                "alice",
                "--signer",
                "alice",
                "--fee-payer",
                &payer,
                "--",
                "increment",
                "--by",
                "2",
            ],
        )
        .timeout(600)
        .run();
    check!(
        send.code == Some(0),
        "`spel send … increment --by 2` exited {:?} (2 means the message did not apply):\n{}",
        send.code,
        send.all()
    );
    send.has("Fee charged:")?;
    // Steps 4-5: the state, whatever wallet home the shell exports.
    let target = format!("alice@{NAME}");
    let count_two = |o: &crate::harness::Out| {
        // spel prints the state on stdout or stderr depending on the command.
        let text = o.all().replace(' ', "");
        o.code == Some(0) && (text.contains("\"count\":\"2\"") || text.contains("\"count\":2"))
    };
    let inspected = cx.poll(60, 3000, || {
        let o = cx
            .lgs(&p.root, &["spel", "--", "inspect", &target])
            .timeout(120)
            .run();
        count_two(&o).then_some(o)
    });
    check!(
        inspected.is_some(),
        "`spel -- inspect {target}` never showed count 2"
    );
    let elsewhere = cx
        .lgs(&p.root, &["spel", "--", "inspect", &target])
        .env("LEE_WALLET_HOME_DIR", cx.work.join("elsewhere"))
        .timeout(120)
        .run();
    check!(
        count_two(&elsewhere),
        "with LEE_WALLET_HOME_DIR exported elsewhere `spel --` did not use the project wallet:\n{}",
        elsewhere.all()
    );

    // Step 6: with localnet down the passthroughs forward the tool's own error.
    cx.localnet_down();
    cx.lgs(&p.root, &["localnet", "stop"]).run();
    let health = cx
        .lgs(&p.root, &["wallet", "--", "check-health"])
        .timeout(120)
        .run();
    let inspect = cx
        .lgs(&p.root, &["spel", "--", "inspect", &target])
        .timeout(120)
        .run();
    let restart = cx.localnet_up(&p);
    health
        .fails()?
        .has("wallet passthrough command failed")?
        .lacks("sequencer appears unavailable")?;
    inspect.fails()?.lacks("sequencer appears unavailable")?;
    restart
}
