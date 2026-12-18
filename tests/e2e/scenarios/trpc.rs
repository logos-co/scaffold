//! `.dogfooding/features/test-node-rpc.md`

use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::fixtures;
use crate::harness::{check, port_free, Ctx, Out, R};
use crate::scenarios::localnet::PORT;
use crate::scenarios::stack;
use crate::scenarios::tnode::{tn, Node};
use crate::scenarios::wallet::new_account;

/// Transactions in the genesis block at the default pin.
const GENESIS_TXS: u64 = 9;
/// A valid public key for the rejected snapshots of TRPC-006.
const SOME_KEY: &str = "0021d1eb961bb1658bf95497a3727fffb7bf93c0f5bb186b1487a63aeef38636f2";
/// An id nobody wrote to.
const NOBODY: &str = "11111111111111111111111111111111";

/// Short blocks, so waiting for a few of them takes seconds.
const FAST: &[&str] = &["--block-create-timeout-ms", "2000"];

fn blocks(v: &Value) -> Vec<Value> {
    v["blocks"].as_array().cloned().unwrap_or_default()
}

/// TRPC-001 — Read and classify blocks and clock state
pub fn blocks_and_clock(cx: &Ctx) -> R {
    let (p, _) = fixtures::tn_prepared(cx, false)?;
    let node = Node::start(cx, &p, FAST)?;
    let waited = node
        .rpc(&["blocks", "wait", "--after", "1", "--count", "2", "--json"])
        .timeout(120)
        .run()
        .json()?;
    let ids: Vec<u64> = blocks(&waited)
        .iter()
        .filter_map(|b| b["block_id"].as_u64())
        .collect();
    check!(
        ids == [2, 3],
        "`blocks wait --after 1 --count 2` returned blocks {ids:?}"
    );

    let range = node
        .rpc(&["blocks", "range", "--from", "1", "--to", "3", "--json"])
        .run()
        .json()?;
    let bs = blocks(&range);
    check!(
        bs.len() == 3,
        "`blocks range --from 1 --to 3` returned {} blocks",
        bs.len()
    );
    let genesis = &bs[0];
    check!(
        genesis["block_id"] == 1
            && genesis["is_genesis"] == true
            && genesis["timestamp"] == 0
            && genesis["transaction_count"] == GENESIS_TXS
            && genesis["has_clock_transaction"] == false
            && genesis["has_user_transactions"] == false,
        "block 1 is not the genesis block with its {GENESIS_TXS} setup transactions: {genesis}"
    );
    // An idle block ends with the two system transactions: the fee
    // settlement and the clock tick.
    for b in &bs[1..] {
        let txs = b["transactions"].as_array().cloned().unwrap_or_default();
        check!(
            b["is_genesis"] == false
                && b["transaction_count"] == 2
                && b["has_clock_transaction"] == true
                && b["has_user_transactions"] == false
                && b["fully_parsed"] == true
                && b["timestamp"].as_u64().is_some_and(|t| t > 0)
                && txs.len() == 2
                && txs.iter().all(|t| t["kind"] == "public")
                && txs.iter().filter(|t| t["is_clock"] == true).count() == 1,
            "an idle post-genesis block does not hold exactly the two system transactions: {b}"
        );
    }

    let head = node.rpc(&["blocks", "head", "--json"]).run().json()?;
    let clock = node.rpc(&["clock", "read", "--json"]).run().json()?;
    let accounts = clock["accounts"].as_array().cloned().unwrap_or_default();
    check!(
        accounts.len() == 1 && accounts[0]["account_id"] == stack::CLOCK,
        "`clock read` should decode the one clock account {}: {clock}",
        stack::CLOCK
    );
    let read_at = clock["read_block_id"].as_u64().unwrap_or(0);
    let head_id = head["block_id"].as_u64().unwrap_or(u64::MAX);
    check!(
        accounts[0]["block_id"].as_u64() == Some(read_at)
            && (head_id..=head_id + 1).contains(&read_at),
        "the clock account does not track the head ({head_id}): {clock}"
    );
    node.rpc(&["clock", "wait-stable", "--samples", "2", "--json"])
        .timeout(120)
        .run()
        .ok()?
        .json()?;
    Ok(())
}

/// TRPC-002 — Transactions end in one definitive outcome
pub fn tx_outcomes(cx: &Ctx) -> R {
    let (p, _) = fixtures::tn_prepared(cx, false)?;
    let node = Node::start(cx, &p, FAST)?;
    let dir = cx.empty_dir("trpc-002");
    let b64 = dir.join("bad.b64");
    let bin = dir.join("bad.bin");
    let junk = dir.join("notb64.txt");
    fs::write(&b64, "AAAA\n").expect("write");
    fs::write(&bin, [0u8, 0, 0]).expect("write");
    fs::write(&junk, "!!!\n").expect("write");
    let s = |p: &std::path::Path| p.to_string_lossy().into_owned();

    let terminal = |out: &Out| -> R<Value> {
        out.fails()?;
        let v = out.json()?;
        check!(v["status"].is_string(), "not one terminal object: {v}");
        Ok(v)
    };
    let text = terminal(
        &node
            .rpc(&["tx", "submit-and-wait", "--file", &s(&b64), "--json"])
            .timeout(180)
            .run(),
    )?;
    check!(
        text["status"] == "rejected" && text["phase"] == "stateless",
        "garbage bytes should be rejected statelessly: {text}"
    );
    let raw = terminal(
        &node
            .rpc(&[
                "tx",
                "submit-and-wait",
                "--file",
                &s(&bin),
                "--encoding",
                "borsh",
                "--json",
            ])
            .timeout(180)
            .run(),
    )?;
    check!(
        raw == text,
        "the same bytes gave {raw} as raw borsh but {text} as base64"
    );

    // A transport failure is never reported as a rejection.
    let dead = tn(
        cx,
        &[
            "tx",
            "submit-and-wait",
            "--url",
            "http://127.0.0.1:1",
            "--file",
            &s(&b64),
            "--json",
        ],
    )
    .timeout(180)
    .run();
    let v = terminal(&dead)?;
    check!(
        v["status"] == "transport_error",
        "an unreachable node gave {v}"
    );

    let submit = terminal(
        &node
            .rpc(&[
                "tx",
                "submit",
                "--file",
                &s(&bin),
                "--encoding",
                "borsh",
                "--json",
            ])
            .run(),
    )?;
    check!(
        submit["status"] == "rejected",
        "`tx submit` of garbage: {submit}"
    );

    let not_b64 = node
        .rpc(&["tx", "submit", "--file", &s(&junk), "--json"])
        .run();
    not_b64
        .fails()?
        .has("invalid base64 transaction encoding")?;
    check!(
        not_b64.stdout.trim().is_empty(),
        "a local decode error still printed JSON: {}",
        not_b64.stdout
    );
    Ok(())
}

/// TRPC-003 — Block-scoped account and proof reads, and account snapshots
pub fn account_and_proof_reads(cx: &Ctx) -> R {
    let (p, _) = fixtures::tn_prepared(cx, false)?;
    let node = Node::start(cx, &p, FAST)?;
    // The clock account always exists.
    let id = stack::CLOCK.to_string();
    let one = node
        .rpc(&["account", "get", "--account-id", &id, "--json"])
        .run()
        .json()?;
    check!(
        one["state"] == "present"
            && one["encoded"].as_str().is_some_and(|e| !e.is_empty())
            && one["balance"].is_u64()
            && one["nonce"].is_u64()
            && one["actor_states"]
                .as_object()
                .is_some_and(|m| !m.is_empty())
            && one["block_id"].is_u64(),
        "`account get` of an existing account: {one}"
    );
    let batch = node
        .rpc(&[
            "account",
            "batch-get",
            "--account-id",
            &id,
            "--account-id",
            NOBODY,
            "--json",
        ])
        .run()
        .json()?;
    let entries = batch["accounts"].as_array().cloned().unwrap_or_default();
    check!(
        batch["block_id"].is_u64()
            && entries.len() == 2
            && entries[0]["state"] == "present"
            && entries[1]["state"] == "missing",
        "`account batch-get` at one block boundary: {batch}"
    );
    let pinned = node
        .rpc(&[
            "account",
            "get",
            "--account-id",
            &id,
            "--at-block",
            "1",
            "--json",
        ])
        .run()
        .json()?;
    check!(
        pinned["block_id"] == 1,
        "`--at-block 1` read at {}",
        pinned["block_id"]
    );

    let invalid = node
        .rpc(&["proof", "get", "--commitment", "00", "--json"])
        .run();
    invalid
        .fails()?
        .has("expected 64 hex characters or base58 of 32 bytes")?;
    let zeros = "0".repeat(64);
    let missing = node
        .rpc(&["proof", "get", "--commitment", &zeros, "--json"])
        .run()
        .json()?;
    check!(
        missing["proof"].is_null() && missing["root"].is_string(),
        "a commitment nobody made should give `proof: null` with a root: {missing}"
    );

    let snap = cx.work.join("trpc-003-accounts.json");
    let _ = fs::remove_file(&snap);
    let written = node
        .rpc(&[
            "snapshot",
            "accounts",
            "--account-id",
            &id,
            "--output",
            &snap.to_string_lossy(),
            "--json",
        ])
        .run()
        .json()?;
    check!(
        written["account_count"] == 1 && written["block_id"].is_u64(),
        "`snapshot accounts` reported {written}"
    );
    let file: Value =
        serde_json::from_str(&fs::read_to_string(&snap).unwrap_or_default()).unwrap_or_default();
    check!(
        file["format"] == "lgs-account-snapshot/1",
        "snapshot file format: {}",
        file["format"]
    );
    Ok(())
}

fn account_state(node: &Node, id: &str) -> R<Value> {
    node.rpc(&["account", "get", "--account-id", id, "--json"])
        .run()
        .json()
}

fn seed(cx: &Ctx, root: &str, input: &Path, output: &Path) -> R<Value> {
    let out = tn(
        cx,
        &[
            "state",
            "seed",
            "--project",
            root,
            "--input",
            &input.to_string_lossy(),
            "--output",
            &output.to_string_lossy(),
            "--json",
        ],
    )
    .run();
    out.ok()?;
    out.json()
}

/// TRPC-005 — Start a node from exactly a seeded state
pub fn seeded_state(cx: &Ctx) -> R {
    let (p, _) = fixtures::tn_prepared(cx, false)?;
    fixtures::main_localnet(cx)?;
    let root = p.root.to_string_lossy().into_owned();
    // Step 1: a fresh account and its initial key.
    let id = new_account(cx, &p, "public")?;
    let keys = cx
        .lgs(
            &p.root,
            &[
                "-q",
                "wallet",
                "--",
                "account",
                "get",
                "--account-id",
                &format!("Public/{id}"),
                "--keys",
            ],
        )
        .run();
    keys.ok()?;
    let Some(key) = keys
        .stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("initial key "))
        .map(str::to_string)
    else {
        crate::harness::fail!(
            "`account get --keys` printed no `initial key`: {}",
            keys.all()
        );
    };
    // Step 2, the control: an unseeded node does not know the account.
    {
        let plain = Node::start(cx, &p, &[])?;
        let v = account_state(&plain, &id)?;
        check!(
            v["state"] == "missing",
            "a fresh account is already on an unseeded node: {v}"
        );
    }
    // Step 3.
    let schema = tn(cx, &["state", "schema", "--project", &root, "--json"])
        .run()
        .json()?;
    let inputs = schema["accepted_inputs"].to_string();
    check!(
        schema["state_format_version"] == "lez-v0.4"
            && inputs.contains("lgs-state-snapshot/2")
            && inputs.contains("sequencer home"),
        "`state schema`: {schema}"
    );
    // Step 4.
    let dir = cx.empty_dir("trpc-005");
    let input = dir.join("seed.json");
    fs::write(
        &input,
        format!(
            "{{\"format\":\"lgs-state-snapshot/2\",\"public_accounts\":[{{\"key\":\"{key}\",\"balance\":4242,\"account_id\":\"{id}\"}}],\"private_accounts\":[]}}"
        ),
    )
    .expect("write seed");
    let seeded_dir = dir.join("seeded");
    let sj = seed(cx, &root, &input, &seeded_dir)?;
    check!(
        sj["seed_kind"] == "config"
            && sj["public_account_count"] == 1
            && sj["state_format_version"] == "lez-v0.4",
        "`state seed` of a snapshot reported {sj}"
    );
    // Step 5: the seeded account, and LEZ's built-in state (the dev funder).
    let node = Node::start(
        cx,
        &p,
        &[
            "--state",
            &seeded_dir.to_string_lossy(),
            "--preserve-work-dir",
        ],
    )?;
    let seeded = account_state(&node, &id)?;
    check!(
        seeded["state"] == "present" && seeded["balance"] == 4242,
        "the seeded account is not funded with 4242: {seeded}"
    );
    check!(
        account_state(&node, stack::DEV_FUNDER)?["state"] == "present",
        "LEZ's built-in dev funder is missing on a seeded node"
    );
    // Step 6: a stopped node's directory resumes verbatim.
    let node_dir = node.dir.clone();
    node.stop().ok()?;
    let resumed_dir = dir.join("resumed");
    let rj = seed(cx, &root, Path::new(&node_dir), &resumed_dir)?;
    let _ = fs::remove_dir_all(&node_dir);
    check!(
        rj["seed_kind"] == "home",
        "`state seed` of a node directory reported {rj}"
    );
    let resumed = Node::start(cx, &p, &["--state", &resumed_dir.to_string_lossy()])?;
    let again = account_state(&resumed, &id)?;
    check!(
        again["state"] == "present" && again["balance"] == 4242,
        "the node resumed from a stopped node's directory lost the seeded account: {again}"
    );
    Ok(())
}

/// TRPC-006 — Bad snapshots are rejected up front
pub fn bad_snapshots(cx: &Ctx) -> R {
    let (p, _) = fixtures::main_created(cx, false)?;
    let root = p.root.to_string_lossy().into_owned();
    let dir = cx.empty_dir("trpc-006");
    let rejected = dir.join("rejected");
    let seeds_before = crate::scenarios::ls(&p.path(".scaffold/test-nodes/seeds"));
    let h = "\"format\":\"lgs-state-snapshot/2\"";
    // (name, snapshot, expected, not expected)
    let cases = [
        (
            "unknown format",
            "{\"format\":\"bogus/1\"}".to_string(),
            vec!["format mismatch"],
            Some("version 1"),
        ),
        (
            "version 1",
            "{\"format\":\"lgs-state-snapshot/1\",\"public_accounts\":[]}".to_string(),
            vec!["format mismatch", "version 1", "key"],
            None,
        ),
        (
            "extra public field",
            format!("{{{h},\"public_accounts\":[{{\"key\":\"{SOME_KEY}\",\"balance\":1,\"nonce\":3}}]}}"),
            vec!["storage schema mismatch", "nonce"],
            None,
        ),
        (
            "foreign pin",
            format!("{{{h},\"lez_commit\":\"deadbeef\",\"public_accounts\":[{{\"key\":\"{SOME_KEY}\",\"balance\":1}}]}}"),
            vec!["lez pin mismatch", "deadbeef"],
            None,
        ),
        (
            "undecodable key",
            format!("{{{h},\"public_accounts\":[{{\"key\":\"zz\",\"balance\":1}}]}}"),
            vec!["account decode error", "is not hex"],
            None,
        ),
    ];
    for (name, body, expected, unexpected) in cases {
        let input = dir.join("bad.json");
        fs::write(&input, body).expect("write");
        let out = tn(
            cx,
            &[
                "state",
                "seed",
                "--project",
                &root,
                "--input",
                &input.to_string_lossy(),
                "--output",
                &rejected.to_string_lossy(),
            ],
        )
        .run();
        out.fails()?;
        for needle in expected {
            check!(
                out.all().contains(needle),
                "{name}: expected {needle:?} in:\n{}",
                out.all()
            );
        }
        if let Some(needle) = unexpected {
            check!(
                !out.all().contains(needle),
                "{name}: did not expect {needle:?} in:\n{}",
                out.all()
            );
        }
    }
    check!(
        !rejected.exists(),
        "a rejected seed still created its output dir"
    );
    check!(
        crate::scenarios::ls(&p.path(".scaffold/test-nodes/seeds")) == seeds_before,
        "a rejected seed left a seeds/seed-* dir"
    );
    Ok(())
}

/// TRPC-007 — A real wallet transaction is observed as committed, also after a database restart
pub fn real_transaction(cx: &Ctx) -> R {
    let (p, _) = fixtures::tn_prepared(cx, false)?;
    // The wallet must exist and have a default account: that needs one
    // localnet session. Then the port is handed to a test node.
    fixtures::main_localnet(cx)?;
    cx.localnet_down();
    cx.lgs(&p.root, &["localnet", "stop"]).run();
    check!(
        port_free(PORT),
        "port {PORT} is busy; the wallet's node cannot start there"
    );

    let port = PORT.to_string();
    let node = Node::start(cx, &p, &["--port", &port, "--preserve-work-dir"])?;
    let head0 = node.rpc(&["blocks", "head", "--json"]).run().json()?["block_id"]
        .as_u64()
        .unwrap_or(0);
    let after = head0.to_string();
    let topup = cx.lgs(&p.root, &["wallet", "topup"]).timeout(600).run();
    topup.ok()?;
    let Some(topup_hash) = topup
        .lines_with("Tx:")
        .first()
        .and_then(|l| l.split("Tx:").nth(1))
        .map(|h| h.trim().to_string())
    else {
        crate::harness::fail!("`wallet topup` printed no `Tx:` line: {}", topup.all());
    };
    let seen = node
        .rpc(&[
            "blocks",
            "wait",
            "--after",
            &after,
            "--count",
            "6",
            "--timeout-sec",
            "180",
            "--json",
        ])
        .timeout(240)
        .run()
        .json()?;
    let bs = blocks(&seen);
    check!(
        bs.iter().all(|b| b["fully_parsed"] == true),
        "a block of real transactions was not fully parsed (wire-format regression): {seen}"
    );
    // The transfer plus the two system transactions.
    let user_tx = bs
        .iter()
        .filter(|b| b["has_user_transactions"] == true && b["transaction_count"] == 3)
        .flat_map(|b| b["transactions"].as_array().cloned().unwrap_or_default())
        .find(|t| t["is_user"] == true && t["kind"] == "public");
    let Some(tx) = user_tx else {
        crate::harness::fail!(
            "no 3-transaction block with an `is_user` transaction after a wallet topup (r0vm missing or wrong version?): {seen}"
        );
    };
    let hash = tx["hash"].as_str().unwrap_or_default().to_string();
    check!(
        hash == topup_hash,
        "the user transaction in the block ({hash}) is not the one topup printed ({topup_hash})"
    );
    let committed = node
        .rpc(&[
            "tx",
            "wait",
            "--hash",
            &hash,
            "--after-block",
            &after,
            "--json",
        ])
        .timeout(180)
        .run();
    committed.ok()?;
    let cv = committed.json()?;
    check!(
        cv["status"] == "committed" && cv["block_id"].is_u64() && cv["timestamp"].is_u64(),
        "`tx wait` of a committed transaction: {cv}"
    );

    // Stop, keep the database, resume from it: the transaction is still found,
    // even when asked to look only after a later block.
    let dir = node.dir.clone();
    node.stop().ok()?;
    check!(
        std::path::Path::new(&dir).is_dir(),
        "`--preserve-work-dir` did not keep {dir}"
    );
    let resumed = Node::start(cx, &p, &["--state", &dir]);
    let result = (|| -> R {
        let resumed = resumed?;
        let later = resumed.rpc(&["blocks", "head", "--json"]).run().json()?["block_id"]
            .as_u64()
            .unwrap_or(0);
        check!(
            later >= cv["block_id"].as_u64().unwrap_or(u64::MAX),
            "the resumed node restarted from genesis"
        );
        let again = resumed
            .rpc(&[
                "tx",
                "wait",
                "--hash",
                &hash,
                "--after-block",
                &later.to_string(),
                "--json",
            ])
            .timeout(180)
            .run();
        again.ok()?;
        let av = again.json()?;
        check!(
            av["status"] == "committed" && av["block_id"] == cv["block_id"],
            "after a database restart `tx wait` gave {av}, expected the original block {}",
            cv["block_id"]
        );
        Ok(())
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}
