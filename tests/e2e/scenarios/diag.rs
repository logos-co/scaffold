//! `.dogfooding/features/diagnostics.md`

use std::fs;

use crate::fixtures;
use crate::harness::{check, Ctx, Listener, Out, Project, Restore, BLACKHOLE, R};
use crate::scenarios::localnet::PORT;
use crate::scenarios::stack;
use crate::scenarios::wallet::set_sequencer_addr;

/// DIAG-005 — Shell completions
pub fn completions(cx: &Ctx) -> R {
    let dir = cx.empty_dir("diag-005");
    let zsh = cx.lgs(&dir, &["completions", "zsh"]).run();
    zsh.ok()?;
    check!(
        zsh.stdout.starts_with("#compdef lgs logos-scaffold"),
        "zsh completions do not start with `#compdef lgs logos-scaffold`: {:?}",
        zsh.stdout.lines().next()
    );
    let bash = cx.lgs(&dir, &["completions", "bash"]).run();
    bash.ok()?;
    for name in ["lgs", "logos-scaffold"] {
        check!(
            bash.stdout
                .split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
                .any(|w| w == name),
            "bash completions never mention `{name}`"
        );
    }
    for shell in ["bash", "zsh"] {
        let help = cx.lgs(&dir, &["completions", shell, "--help"]).run();
        help.ok()?.has(&format!("lgs completions {shell} >"))?;
    }
    Ok(())
}

/// One row of `doctor`'s table with the remediation printed under it.
#[derive(Debug, Default, Clone)]
pub struct Row {
    pub status: String,
    pub name: String,
    pub detail: String,
    pub remediation: String,
}

pub fn rows(out: &Out) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for line in out.stdout.lines() {
        let parts: Vec<&str> = line.splitn(3, " | ").collect();
        if parts.len() == 3 && ["PASS", "WARN", "FAIL"].contains(&parts[0]) {
            rows.push(Row {
                status: parts[0].into(),
                name: parts[1].trim().into(),
                detail: parts[2].into(),
                remediation: String::new(),
            });
        } else if let (Some(text), Some(last)) = (
            line.trim_start().strip_prefix("remediation:"),
            rows.last_mut(),
        ) {
            last.remediation = text.trim().into();
        }
    }
    rows
}

pub fn row(out: &Out, name: &str) -> Row {
    rows(out)
        .into_iter()
        .find(|r| r.name == name)
        .unwrap_or_default()
}

fn doctor(cx: &Ctx, p: &Project) -> Out {
    cx.lgs(&p.root, &["-q", "doctor"]).timeout(300).run()
}

/// spel v0.7.0's commit: a release other than the stack's.
const SPEL_V070: &str = "4107dcb14ec0eb64e9e80a9691a3df0b9acd3c2b";

/// DIAG-001 — doctor gives actionable checks, also as JSON
pub fn doctor_checks(cx: &Ctx) -> R {
    let (p, _) = fixtures::main_built(cx, false)?;
    // Step 1: every row that is not a pass says what to do.
    let out = doctor(cx, &p);
    let all = rows(&out);
    check!(
        all.len() > 10,
        "doctor printed only {} rows:\n{}",
        all.len(),
        out.stdout
    );
    for r in all.iter().filter(|r| r.status != "PASS") {
        check!(
            !r.remediation.is_empty(),
            "doctor row without a next step: {r:?}"
        );
    }
    let guest = row(&out, "guest build");
    check!(
        guest.detail.starts_with("local"),
        "`guest build` does not name the mode: {guest:?}"
    );
    for name in [
        "lez pin matches scaffold default",
        "spel pin matches scaffold default",
        "spel vendors matching LEZ",
        "project code targets the LEZ pin",
        "cache root",
    ] {
        check!(
            row(&out, name).status == "PASS",
            "doctor's `{name}` row is not PASS on a fresh project: {:?}",
            row(&out, name)
        );
    }
    let v = cx
        .lgs(&p.root, &["doctor", "--json"])
        .timeout(300)
        .run()
        .json()?;
    for key in ["status", "summary", "checks", "next_steps"] {
        check!(!v[key].is_null(), "`doctor --json` has no `{key}`");
    }
    let verdicts = |out: &Out| -> Vec<(String, String)> {
        rows(out).into_iter().map(|r| (r.name, r.status)).collect()
    };
    let baseline = verdicts(&out);

    // Step 2: spel pinned to another release.
    {
        let _restore = Restore::of(&p.path("scaffold.toml"));
        let toml = p.toml();
        let other = toml.replacen(stack::SPEL_SHA, SPEL_V070, 1);
        check!(
            other != toml,
            "could not edit [repos.spel].pin in scaffold.toml"
        );
        fs::write(p.path("scaffold.toml"), other).expect("write scaffold.toml");
        let out = doctor(cx, &p);
        let pin = row(&out, "spel pin matches scaffold default");
        check!(
            pin.status == "WARN"
                && pin.detail.contains(SPEL_V070)
                && pin.detail.contains(stack::SPEL_SHA)
                && pin.remediation.contains(stack::SPEL_SHA),
            "`spel pin matches scaffold default` for a v0.7.0 pin: {pin:?}"
        );
        for name in ["repo spel", "spel binary"] {
            let r = row(&out, name);
            check!(
                r.status == "FAIL" && r.remediation.contains("logos-scaffold setup"),
                "`{name}` for a spel pin that is not set up: {r:?}"
            );
        }
        let vendors = row(&out, "spel vendors matching LEZ");
        check!(
            vendors.detail.contains("skipped"),
            "`spel vendors matching LEZ` should be skipped until that spel is cloned: {vendors:?}"
        );
    }

    // Step 3: a leftover [circuits] table is ignored like any unknown table.
    {
        let _restore = Restore::of(&p.path("scaffold.toml"));
        p.append_toml("\n[circuits]\nversion = \"0.4.2\"\n");
        let out = doctor(cx, &p);
        out.ok()?;
        check!(
            verdicts(&out) == baseline,
            "a leftover [circuits] table changed doctor's verdicts:\n{}",
            out.stdout
        );
    }

    // Step 4: a container runtime that never answers costs one bounded probe.
    if cx.sh(&p.root, "command -v docker").run().code != Some(0) {
        cx.note("step 4 (hanging DOCKER_HOST) not run: no docker CLI on PATH");
        return Ok(());
    }
    let (docker_mode, created) = fixtures::create(cx, "diag-docker", &[]);
    created.ok()?;
    let hang = Listener::bind(0, false)?;
    let out = cx
        .lgs(&docker_mode.root, &["-q", "doctor"])
        .env("DOCKER_HOST", format!("tcp://127.0.0.1:{}", hang.port))
        .timeout(120)
        .run();
    out.within(40.0)?;
    let runtime = row(&out, "container runtime");
    let guest = row(&out, "guest build");
    for (r, status) in [(&runtime, "WARN"), (&guest, "FAIL")] {
        check!(
            r.status == status
                && r.detail.contains("`docker info` did not answer within 10s")
                && r.remediation.contains("DOCKER_HOST")
                && !r.remediation.contains("127.0.0.1"),
            "with a hanging DOCKER_HOST, expected {status} naming the variable but not its value: {r:?}"
        );
    }
    Ok(())
}

/// DIAG-004 — report produces a support bundle without wallet secrets
pub fn report_bundle(cx: &Ctx) -> R {
    let (p, _) = fixtures::main_built(cx, false)?;
    let out = cx
        .lgs(&p.root, &["report", "--tail", "200"])
        .timeout(300)
        .run();
    out.ok()?.has(".scaffold/reports/")?.has("nspect")?;
    check!(
        crate::scenarios::ls(&p.path(".scaffold/reports"))
            .iter()
            .any(|f| f.ends_with(".tar.gz")),
        "`report` left no archive in .scaffold/reports"
    );
    let archive = p.path("artifacts/support-report.tar.gz");
    let archive_s = archive.to_string_lossy().into_owned();
    cx.lgs(&p.root, &["report", "--out", &archive_s])
        .timeout(300)
        .run()
        .ok()?;
    check!(archive.is_file(), "`report --out` wrote no archive");
    let listing = cx.cmd(&p.root, "tar", &["-tzf", &archive_s]).run();
    listing.ok()?;
    for required in [
        "README.txt",
        "manifest.json",
        "diagnostics/doctor.json",
        "diagnostics/localnet-status.json",
        "summaries/build-evidence.json",
    ] {
        check!(
            listing.stdout.lines().any(|l| l.ends_with(required)),
            "the archive has no {required}:\n{}",
            listing.stdout
        );
    }
    check!(
        !listing
            .stdout
            .lines()
            .any(|l| l.contains("wallet/") || l.contains("storage.json")),
        "the archive contains wallet files:\n{}",
        listing.stdout
    );
    // No absolute local paths: neither the home directory nor the project root.
    let content = cx.cmd(&p.root, "tar", &["-xzf", &archive_s, "-O"]).run();
    let mut leaks = vec![p.root.to_string_lossy().into_owned()];
    if let Some(home) = std::env::var_os("HOME").filter(|h| h.len() > 1) {
        leaks.push(home.to_string_lossy().into_owned());
    }
    for leak in leaks {
        check!(
            !content.stdout.contains(&leak),
            "the archive contains the local path {leak}"
        );
    }

    // `report` embeds doctor, so it inherits the bounded runtime probe.
    if cx.sh(&p.root, "command -v docker").run().code == Some(0) {
        let hang = Listener::bind(0, false)?;
        let bounded = cx
            .work
            .join("report-bounded.tar.gz")
            .to_string_lossy()
            .into_owned();
        cx.lgs(&p.root, &["report", "--out", &bounded])
            .env("DOCKER_HOST", format!("tcp://127.0.0.1:{}", hang.port))
            .timeout(120)
            .run()
            .ok()?
            .within(40.0)?;
    } else {
        cx.note("bounded-probe step not run: no docker CLI on PATH");
    }
    Ok(())
}

/// DIAG-006 — doctor checks the wallet's sequencer address
pub fn wallet_sequencer_address(cx: &Ctx) -> R {
    let p = fixtures::main_localnet(cx)?;
    let config = p.wallet_config();
    let net = |out: &Out| row(out, "wallet network config");
    let local = format!("http://127.0.0.1:{PORT}");

    // Step 1.
    let out = doctor(cx, &p);
    check!(
        net(&out).status == "PASS",
        "a fresh setup should pass: {:?}",
        net(&out)
    );

    // Steps 2-3: an address that never answers costs seconds, not minutes,
    // and a top-level key the wallet never reads does not change that.
    if cx.caps.blackhole {
        let far = format!("http://{BLACKHOLE}:{PORT}");
        let _g = set_sequencer_addr(&p, &far)?;
        let out = doctor(cx, &p);
        out.within(60.0)?;
        let r = net(&out);
        check!(
            r.status == "WARN"
                && r.detail.contains(&far)
                && r.remediation.contains(&format!(
                    "Set sequencer.sequencer_addr in .scaffold/wallet/wallet_config.json to {local}"
                )),
            "`wallet network config` for an unreachable address: {r:?}"
        );
        let usable = row(&out, "wallet usability");
        check!(
            usable.status == "WARN"
                && usable.detail.contains(&format!(
                    "wallet cannot reach its configured sequencer at {far}"
                )),
            "`wallet usability` for an unreachable address: {usable:?}"
        );
        let mut v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap_or_default())
                .unwrap_or_default();
        v["sequencer_addr"] = serde_json::Value::String(local.clone());
        fs::write(&config, v.to_string()).expect("write wallet config");
        let r = net(&doctor(cx, &p));
        check!(
            r.status == "WARN" && r.detail.contains(&far),
            "an unread top-level sequencer_addr changed the verdict: {r:?}"
        );
    } else {
        cx.note(format!(
            "steps 2-3 not run: {BLACKHOLE} is not a black hole on this host"
        ));
    }
    // Step 4: a wrong port is not a prefix match.
    {
        let _g = set_sequencer_addr(&p, &format!("{local}0"))?;
        let r = net(&doctor(cx, &p));
        check!(
            r.status == "WARN" && r.detail.contains(&format!("127.0.0.1:{PORT}0")),
            "port {PORT}0 must not pass for {PORT}: {r:?}"
        );
    }
    // Step 5: only a top-level key, which the wallet does not read.
    let _restore = Restore::of(&config);
    fs::write(&config, format!("{{\"sequencer_addr\": \"{local}\"}}")).expect("write");
    let r = net(&doctor(cx, &p));
    check!(
        r.status == "WARN"
            && r.detail
                .contains("wallet config names no sequencer address"),
        "a config with only a top-level sequencer_addr: {r:?}"
    );
    // Step 6: a file that does not parse.
    fs::write(&config, "{ \"sequencer\": { ").expect("write");
    let r = net(&doctor(cx, &p));
    check!(
        r.status == "WARN"
            && r.detail.contains("could not")
            && r.remediation.contains("logos-scaffold setup"),
        "unparseable config: {r:?}"
    );
    Ok(())
}
