//! `.dogfooding/features/deploy.md`
//!
//! The suite builds guests with the host toolchain, so the artefacts `deploy`
//! ships are under `target/riscv-guest/…/release/`.

use std::collections::BTreeMap;
use std::fs;

use crate::fixtures;
use crate::harness::{check, Ctx, MovedAway, Out, Project, BLACKHOLE, R};
use crate::scenarios::build::{guest_bins, programs};
use crate::scenarios::localnet::PORT;
use crate::scenarios::wallet::set_sequencer_addr;

/// `.scaffold/state/deployments.json`: program name → on-chain address.
pub fn deployments(p: &Project) -> R<BTreeMap<String, String>> {
    let text = p.read(".scaffold/state/deployments.json");
    let v: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => crate::harness::fail!("deployments.json does not parse ({e}): {text:?}"),
    };
    Ok(v.as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default())
}

/// The `program_id: <address>` values a human `deploy` printed, in order.
pub fn printed_ids(out: &Out) -> Vec<String> {
    out.lines_with("program_id:")
        .iter()
        .filter_map(|l| l.split("program_id:").nth(1))
        .map(|id| id.trim().to_string())
        .collect()
}

/// DEPLOY-001 — Deploy all discovered programs
pub fn deploy_all(cx: &Ctx) -> R {
    let (p, out) = fixtures::main_deployed(cx, true)?;
    let programs = programs(&p);
    check!(programs.len() > 1, "the template has only {programs:?}");
    for program in &programs {
        out.has(&format!("OK  {program} deployed"))?;
    }
    let ids = printed_ids(&out);
    check!(
        ids.len() == programs.len(),
        "{} program_id lines for {} programs: {ids:?}",
        ids.len(),
        programs.len()
    );
    out.has(&format!("Succeeded: {}", programs.len()))?
        .has("Failed: 0")?;
    // The last build was a local one (BUILD-005): its release artefacts ship,
    // paid by the project default, and spel keeps no spel.toml record.
    let payer = format!(
        "--fee-payer Public/{}",
        p.default_address().unwrap_or_default()
    );
    let echoed = out.lines_with("spel deploy");
    check!(
        echoed.len() >= programs.len()
            && echoed.iter().all(|l| {
                l.contains("/target/riscv-guest/")
                    && l.contains("/release/")
                    && l.contains(&payer)
                    && l.contains("--no-save")
            }),
        "deploy did not ship the local build's release artefacts with `{payer} --no-save`: {echoed:?}"
    );
    check!(
        cx.localnet_status(&p)?["ready"] == true,
        "localnet is not ready after the deploy"
    );
    // Step 2: every printed address is recorded under its program.
    let recorded = deployments(&p)?;
    let mut names: Vec<&String> = recorded.keys().collect();
    names.sort();
    let mut expected: Vec<&String> = programs.iter().collect();
    expected.sort();
    check!(
        names == expected,
        "deployments.json names {names:?}, the project has {expected:?}"
    );
    for id in &ids {
        check!(
            recorded.values().any(|v| v == id),
            "printed program_id {id} is not in deployments.json: {recorded:?}"
        );
    }
    // Step 3: the address holds a deployed program.
    let hello = recorded.get("hello_world").cloned().unwrap_or_default();
    let info = cx
        .lgs(
            &p.root,
            &["spel", "--", "--program", &hello, "program-info"],
        )
        .timeout(120)
        .run();
    info.ok()?;
    check!(
        info.all().to_lowercase().contains("image"),
        "`spel program-info` at hello_world's address shows no deployed program (no image ID):\n{}",
        info.all()
    );
    Ok(())
}

/// DEPLOY-002 — Deploy one program by name or path, with JSON output
pub fn deploy_one(cx: &Ctx) -> R {
    let (p, _) = fixtures::main_deployed(cx, false)?;
    let before = deployments(&p)?.get("hello_world").cloned();
    let by_name = cx
        .lgs(&p.root, &["deploy", "hello_world"])
        .timeout(600)
        .run();
    by_name
        .ok()?
        .has("OK  hello_world deployed")?
        .has("program_id:")?
        .has("Succeeded: 1")?
        .has("Failed: 0")?;
    check!(
        by_name
            .lines_with(" deployed")
            .iter()
            .filter(|l| l.starts_with("OK"))
            .count()
            == 1,
        "`deploy hello_world` deployed more than one program:\n{}",
        by_name.stdout
    );
    let id = printed_ids(&by_name).pop().unwrap_or_default();
    check!(
        Some(&id) != before.as_ref(),
        "a new deploy of hello_world reused its old address {id}: every deploy is a new program"
    );

    let entry_ok = |e: &serde_json::Value| {
        e["status"] == "deployed"
            && e["program"] == "hello_world"
            && e["program_id"].as_str().is_some_and(|id| !id.is_empty())
            && e.get("tx").is_none()
    };
    let one_entry = |v: &serde_json::Value| {
        v["deploys"]
            .as_array()
            .is_some_and(|a| a.len() == 1 && entry_ok(&a[0]))
    };
    let v = cx
        .lgs(&p.root, &["deploy", "hello_world", "--json"])
        .timeout(600)
        .run()
        .json()?;
    check!(one_entry(&v), "`deploy hello_world --json`: {v}");

    let bins = guest_bins(&p.path("target"), "hello_world.bin");
    let Some(bin) = bins.iter().find(|b| b.ends_with("hello_world.bin")) else {
        crate::harness::blocked!("no hello_world.bin under target/");
    };
    let bin = bin.to_string_lossy().into_owned();
    cx.lgs(&p.root, &["deploy", "--program-path", &bin])
        .timeout(600)
        .run()
        .ok()?
        .has("OK")?
        .has(&bin)?;
    let by_path = cx
        .lgs(&p.root, &["deploy", "--program-path", &bin, "--json"])
        .timeout(600)
        .run()
        .json()?;
    check!(
        by_path["deploys"][0]["status"] == "deployed"
            && by_path["deploys"][0]["program_id"].is_string(),
        "`deploy --program-path --json` is not a `deploys` list with a deployed entry: {by_path}"
    );
    Ok(())
}

/// DEPLOY-005 — Unknown program or missing binaries give an actionable error
pub fn unknown_or_missing(cx: &Ctx) -> R {
    let (p, _) = fixtures::main_deployed(cx, false)?;
    cx.lgs(&p.root, &["deploy", "nonexistent_program"])
        .run()
        .fails()?
        .has("unknown program")?
        .has("hello_world")?;

    // Move the artefacts away (and back): nothing has to be rebuilt.
    let _docker = MovedAway::new(&p.path("target/riscv-guest-docker"));
    let Some(_local) = MovedAway::new(&p.path("target/riscv-guest")) else {
        crate::harness::blocked!("no target/riscv-guest to move aside");
    };
    let out = cx.lgs(&p.root, &["deploy"]).timeout(120).run();
    out.fails()?
        .has("missing binary `hello_world.bin` (searched: ")?
        .has("logos-scaffold build")?
        .has("Succeeded: 0")?;
    // The four search roots, in ranking order.
    let line = out
        .lines_with("missing binary `hello_world.bin`")
        .first()
        .cloned()
        .unwrap_or_default();
    let root = p.root.to_string_lossy().into_owned();
    let expected = [
        "target/riscv-guest-docker",
        "target/riscv-guest",
        "methods/target",
        "guest/target",
    ]
    .map(|r| format!("{root}/{r}"))
    .join(", ");
    check!(
        line.contains(&format!("(searched: {expected})")),
        "the error does not list the search roots in order ({expected}): {line}"
    );
    Ok(())
}

/// DEPLOY-006 — Unreachable sequencer fails fast with a hint
pub fn unreachable_sequencer(cx: &Ctx) -> R {
    let (p, _) = fixtures::main_deployed(cx, false)?;
    // Step 1: nothing listening.
    cx.localnet_down();
    cx.lgs(&p.root, &["localnet", "stop"]).run();
    let refused = cx.lgs(&p.root, &["deploy"]).timeout(60).run();
    refused
        .fails()?
        .within(15.0)?
        .has("cannot deploy programs:")?
        .has(&format!(
            "sequencer appears unavailable at http://127.0.0.1:{PORT}"
        ))?
        .has("logos-scaffold localnet start")?
        .lacks("reachability probe failed")?;

    // Steps 2-3: an address that never answers.
    if cx.caps.blackhole {
        let addr = format!("http://{BLACKHOLE}:{PORT}");
        let _guard = set_sequencer_addr(&p, &addr)?;
        let hung = cx.lgs(&p.root, &["deploy"]).timeout(120).run();
        hung.fails()?
            .within(30.0)?
            .has(&format!("sequencer appears unavailable at {addr}"))?
            .lacks("reachability probe failed")?;
    } else {
        cx.note(format!(
            "step 3 not run: {BLACKHOLE} is not a black hole on this host"
        ));
    }
    cx.localnet_up(&p)
}

/// DEPLOY-007 — Deploy ranks only the owned docker artefact first
pub fn artefact_ranking(cx: &Ctx) -> R {
    let (p, _) = fixtures::main_deployed(cx, false)?;
    let release = guest_bins(&p.path("target/riscv-guest"), "/release/");
    let find = |name: &str| release.iter().find(|b| b.ends_with(name)).cloned();
    let (Some(hello), Some(other)) = (find("hello_world.bin"), find("simple_tail_call.bin")) else {
        crate::harness::blocked!("the local build's release artefacts are missing");
    };

    // A docker artefact in a root this project kind does not own is ignored.
    let planted_dir = p.path("guest/target/riscv32im-risc0-zkvm-elf/docker");
    fs::create_dir_all(&planted_dir).expect("mkdir");
    fs::copy(&other, planted_dir.join("hello_world.bin")).expect("plant");
    let out = cx
        .lgs(&p.root, &["deploy", "hello_world"])
        .timeout(600)
        .run();
    let _ = fs::remove_dir_all(p.path("guest"));
    out.ok()?.has("note: ignoring")?;
    let echoed = out.lines_with("spel deploy").join("\n");
    check!(
        echoed.contains(&*hello.to_string_lossy()) && !echoed.contains("/guest/target"),
        "deploy did not ship the project's own artefact: {echoed}"
    );
    check!(
        out.lines_with("note: ignoring")
            .iter()
            .any(|l| l.contains("/guest/target/") && l.contains("hello_world.bin")),
        "the `note: ignoring` line does not name the planted file"
    );

    // A docker artefact in the owned root outranks the release one.
    let owned_dir = p.path("target/riscv-guest-docker/riscv32im-risc0-zkvm-elf/docker");
    fs::create_dir_all(&owned_dir).expect("mkdir");
    fs::copy(&hello, owned_dir.join("hello_world.bin")).expect("copy");
    let out = cx
        .lgs(&p.root, &["deploy", "hello_world"])
        .timeout(600)
        .run();
    let _ = fs::remove_dir_all(p.path("target/riscv-guest-docker"));
    out.ok()?;
    let echoed = out.lines_with("spel deploy").join("\n");
    check!(
        echoed.contains("target/riscv-guest-docker") && echoed.contains("/docker/hello_world.bin"),
        "an owned docker artefact did not outrank the release one: {echoed}"
    );
    Ok(())
}
