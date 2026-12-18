//! `.dogfooding/features/example-runners.md`
//!
//! The template ships LEZ's own `examples/program_deployment` clients. Each
//! one deploys the program it needs from the binary it is given, paid by the
//! project default, then sends it a transaction.

use std::path::PathBuf;

use crate::fixtures::{self, BUILD_TIMEOUT};
use crate::harness::{check, Ctx, Out, Project, R};
use crate::scenarios::build::guest_bins;
use crate::scenarios::stack;
use crate::scenarios::wallet::new_account;

/// The directory holding the guest binaries of the last (local) build.
fn bin_dir(p: &Project) -> R<PathBuf> {
    let bins = guest_bins(&p.path("target/riscv-guest"), "/release/");
    match bins
        .iter()
        .find(|b| b.ends_with("hello_world.bin"))
        .and_then(|b| b.parent())
    {
        Some(dir) => Ok(dir.to_path_buf()),
        None => crate::harness::blocked!("no release hello_world.bin under target/riscv-guest"),
    }
}

/// `cargo run --bin <bin> -- <args…>` in the project, with the environment
/// the scenarios' common block exports.
fn runner(cx: &Ctx, p: &Project, bin: &str, args: &[&str]) -> Out {
    let mut argv = vec!["run", "--quiet", "--bin", bin, "--"];
    argv.extend_from_slice(args);
    cx.cmd(&p.root, "cargo", &argv)
        .env("LEE_WALLET_HOME_DIR", p.path(".scaffold/wallet"))
        .env("RISC0_DEV_MODE", "1")
        .timeout(BUILD_TIMEOUT)
        .run()
}

/// The `program_id`s of `Deployed Program with {"program_id":"…"}` lines.
fn deployed_ids(out: &Out) -> Vec<String> {
    out.lines_with("Deployed Program with")
        .iter()
        .filter_map(|l| {
            let json = &l[l.find('{')?..];
            let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
            Some(v["program_id"].as_str()?.to_string())
        })
        .collect()
}

/// A runner that exited 0 after deploying and landing its transaction.
fn landed(out: &Out, what: &str) -> R<Vec<String>> {
    out.ok()?.has("Transaction is included in block")?;
    let ids = deployed_ids(out);
    check!(
        !ids.is_empty(),
        "{what} printed no `Deployed Program with {{\"program_id\":…}}` line:\n{}",
        out.all()
    );
    Ok(ids)
}

/// `(program, record hex)` pairs of `wallet account get --scope all`: a
/// `Record of program <address>` line followed by the record as hex.
fn records(out: &Out) -> Vec<(String, String)> {
    let lines: Vec<&str> = out.stdout.lines().map(str::trim).collect();
    lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            let program = l.strip_prefix("Record of program ")?;
            let hex = lines.get(i + 1)?.trim_start_matches("0x");
            Some((program.trim_end_matches(':').to_string(), hex.to_string()))
        })
        .collect()
}

fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

/// Read `full_id` until it holds `text` from `program` (any program when
/// `None`). A write lands with a following block, so a read straight after
/// the runner can still show the account uninitialized.
fn expect_record(
    cx: &Ctx,
    p: &Project,
    full_id: &str,
    program: Option<&str>,
    text: &str,
    sync_private: bool,
) -> R {
    let want = hex(text);
    let mut last = Out::default();
    let seen = cx.poll(90, 3000, || {
        if sync_private {
            cx.lgs(&p.root, &["-q", "wallet", "--", "account", "sync-private"])
                .timeout(120)
                .run();
        }
        last = cx
            .lgs(
                &p.root,
                &[
                    "-q",
                    "wallet",
                    "--",
                    "account",
                    "get",
                    "--account-id",
                    full_id,
                    "--scope",
                    "all",
                ],
            )
            .run();
        records(&last)
            .iter()
            .any(|(prog, h)| *h == want && program.is_none_or(|want_prog| prog == want_prog))
            .then_some(())
    });
    check!(
        seen.is_some(),
        "{full_id} never held a record {want} ({text:?}) of program {}. Last read:\n{}",
        program.unwrap_or("<any>"),
        last.all()
    );
    Ok(())
}

fn payer(p: &Project) -> R<String> {
    match p.default_address() {
        Some(a) => Ok(a),
        None => crate::harness::blocked!("the project has no default account to pay with"),
    }
}

/// Built, localnet up and the default account funded: what every runner needs.
fn ready(cx: &Ctx) -> R<(Project, PathBuf, String)> {
    let (p, _) = fixtures::main_built(cx, false)?;
    fixtures::main_topped_up(cx, false)?;
    let dir = bin_dir(&p)?;
    let payer = payer(&p)?;
    Ok((p, dir, payer))
}

fn bin(dir: &std::path::Path, name: &str) -> String {
    dir.join(format!("{name}.bin"))
        .to_string_lossy()
        .into_owned()
}

/// RUNNER-001 — Public runners deploy their program and write their data on chain
pub fn public_runners(cx: &Ctx) -> R {
    let (p, dir, payer) = ready(cx)?;
    let a = new_account(cx, &p, "public")?;
    let b = new_account(cx, &p, "public")?;
    let hello = runner(
        cx,
        &p,
        "run_hello_world",
        &[&bin(&dir, "hello_world"), &a, &payer],
    );
    let hello_ids = landed(&hello, "run_hello_world")?;
    let moved = runner(
        cx,
        &p,
        "run_hello_world_with_move_function",
        &[
            &bin(&dir, "hello_world_with_move_function"),
            &payer,
            "write-public",
            &b,
            "dogfood-test-message",
        ],
    );
    let moved_ids = landed(&moved, "run_hello_world_with_move_function")?;
    check!(
        hello_ids[0] != moved_ids[0],
        "two runners reported the same program_id {}",
        hello_ids[0]
    );
    expect_record(
        cx,
        &p,
        &format!("Public/{a}"),
        Some(&hello_ids[0]),
        "Hola mundo!",
        false,
    )?;
    expect_record(
        cx,
        &p,
        &format!("Public/{b}"),
        Some(&moved_ids[0]),
        "dogfood-test-message",
        false,
    )?;
    let c = new_account(cx, &p, "public")?;
    let auth = runner(
        cx,
        &p,
        "run_hello_world_with_authorization",
        &[&bin(&dir, "hello_world_with_authorization"), &c, &payer],
    );
    landed(&auth, "run_hello_world_with_authorization")?;
    Ok(())
}

/// RUNNER-004 — A private runner's write is visible after sync-private
pub fn private_runner(cx: &Ctx) -> R {
    let (p, dir, payer) = ready(cx)?;
    // Step 1: the host risc0-zkvm is the provisioned r0vm's version.
    let lock = p.read("Cargo.lock");
    let locked = lock
        .split("name = \"risc0-zkvm\"\n")
        .nth(1)
        .and_then(|rest| rest.lines().next())
        .unwrap_or_default()
        .to_string();
    check!(
        locked == format!("version = \"{}\"", stack::RISC0),
        "Cargo.lock resolves risc0-zkvm to {locked:?}, not the provisioned r0vm's {}",
        stack::RISC0
    );
    // Step 2: fund the private account; topup sets RISC0_DEV_MODE itself.
    let id = new_account(cx, &p, "private")?;
    cx.lgs(
        &p.root,
        &["wallet", "topup", "--address", &format!("Private/{id}")],
    )
    .env_remove("RISC0_DEV_MODE")
    .timeout(900)
    .run()
    .ok()?
    .has("Tx:")?;
    // Step 3.
    let out = runner(
        cx,
        &p,
        "run_hello_world_private",
        &[&bin(&dir, "hello_world"), &id, &payer],
    );
    out.ok()?;
    let ids = deployed_ids(&out);
    check!(
        !ids.is_empty(),
        "run_hello_world_private printed no program_id:\n{}",
        out.all()
    );
    // Step 4.
    expect_record(
        cx,
        &p,
        &format!("Private/{id}"),
        Some(&ids[0]),
        "Hola mundo!",
        true,
    )
}

/// RUNNER-005 — Tail-call and PDA runners land their writes through a second program
pub fn tail_call(cx: &Ctx) -> R {
    let (p, dir, payer) = ready(cx)?;
    let t = new_account(cx, &p, "public")?;
    let out = runner(
        cx,
        &p,
        "run_hello_world_through_tail_call",
        &[
            &bin(&dir, "simple_tail_call"),
            &bin(&dir, "hello_world"),
            &t,
            &payer,
        ],
    );
    out.ok()?;
    expect_record(
        cx,
        &p,
        &format!("Public/{t}"),
        None,
        "Hello from tail call",
        false,
    )?;
    let pda = runner(
        cx,
        &p,
        "run_hello_world_with_authorization_through_tail_call_with_pda",
        &[
            &bin(&dir, "tail_call_with_pda"),
            &bin(&dir, "hello_world_with_authorization"),
            &payer,
        ],
    );
    pda.ok()?
        .has("The program derived account id is:")?
        .has("Transaction is included in block")?;
    Ok(())
}
