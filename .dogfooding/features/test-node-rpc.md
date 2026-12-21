---
feature: test-node-rpc
prefix: TRPC
surface: cli
scenarios:
  - id: TRPC-001
    title: Read and classify blocks and clock state
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 T2
    depends_on: [TNODE-003]
  - id: TRPC-002
    title: Transactions end in one definitive outcome
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 T2
    depends_on: [TNODE-003]
  - id: TRPC-003
    title: Block-scoped account and proof reads, and account snapshots
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 T2
    depends_on: [TNODE-003]
  - id: TRPC-005
    title: Start a node from exactly a seeded state
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 T3
    depends_on: [TNODE-002]
  - id: TRPC-006
    title: Bad snapshots are rejected up front
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 T3
    depends_on: [TNODE-001]
  - id: TRPC-007
    title: A real wallet transaction is observed as committed, also after a database restart
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 T4
    depends_on: [TNODE-002, BUILD-001]
retired: [TRPC-004, TRPC-008]
---

# Test-node RPC

These subcommands give integration tests typed observations of a running node instead of
hand-rolled JSON-RPC: terminal transaction outcomes, classified blocks, clock state,
block-scoped account and proof reads, and caller-provided state seeding. They take `--url`,
so they run anywhere once the node URL is known. The same calls exist on
`api::testnode::TestNodeClient`. The most valuable check is against a real node, where the
borsh parsers meet genuine sequencer bytes. Related:
[Test-node lifecycle](test-node-lifecycle.md), [Wallet](wallet.md).

`tn` is `"$SCAFFOLD_BIN" test-node`. TRPC-001 to TRPC-003 share one plain node:

```bash
SJ=$(tn start --project "$P" --json); TN_URL=$(echo "$SJ" | jq -r .rpc_url); NODE=$(echo "$SJ" | jq -r .state_dir)
# … scenarios … then: tn stop --node "$NODE" --project "$P"
```

At the default pin (LEZ v0.4.1) there is one clock account,
`CLOCK=4BdcjoXkq786TMWcBGGHqcxeLYMZmn17rL4eM9ZyRWNT` (`/LEZ/ClockProgramAccount/0000000`), a
convenient account that always exists.

## TRPC-001 — Read and classify blocks and clock state

### Expected
`blocks head`/`range` report each block's real `block_id` and `timestamp` and classify it.
Genesis is block 1 (`is_genesis: true`, timestamp 0): it carries the chain's setup
transactions (9 at the default pin), with `has_clock_transaction: false` and
`has_user_transactions: false`. Every later block ends with two system transactions, the
fee settlement and the clock tick, so a block with no user activity has
`transaction_count: 2`, `has_clock_transaction: true`, `has_user_transactions: false`, both
txs `kind: "public"` (one `is_clock: true`), and `fully_parsed: true`. `blocks wait --after
N --count K` returns K blocks after N. `clock read` decodes the clock account, whose
`block_id` tracks the head. `clock wait-stable` returns only after consecutive identical
samples, or a retryable timeout.

### Preconditions
The shared node.

### Steps
1. `tn blocks wait --url "$TN_URL" --after 1 --count 2 --json | jq -c '.blocks[] | {block_id, transaction_count}'`
2. `tn blocks range --url "$TN_URL" --from 1 --to 3 --json | jq -c '.blocks[] | {block_id, timestamp, is_genesis, transaction_count, has_clock_transaction, has_user_transactions, fully_parsed, tx: [.transactions[] | {kind, is_clock}] | unique}'`
3. `tn blocks head --url "$TN_URL" --json | jq .block_id; tn clock read --url "$TN_URL" --json`
4. `tn clock wait-stable --url "$TN_URL" --samples 2 --json`

### Success criteria
- Step 1 returns blocks 2 and 3.
- Step 2: block 1 is genesis (its setup transactions, both `has_…` flags `false`); blocks 2
  and 3 hold the two system transactions only, with `fully_parsed: true`.
- Step 3: the clock account decodes, with `read_block_id` and its `block_id` equal to the
  head's.
- Step 4 returns a stable sample and exits 0.

### Notes
A range with a missing block fails as a whole.

## TRPC-002 — Transactions end in one definitive outcome

### Expected
`tx submit-and-wait --json` prints exactly one terminal object: `committed` (with the actual
`block_id` and `timestamp`), `rejected` (`phase: stateless|stateful`), `timeout`,
`transport_error` or `wire_mismatch`. It exits non-zero for anything but `committed`.
Transport failures are never reported as rejections, and a stateful rejection needs
multi-block observation plus a chain scan. `tx submit` returns a hash or a structured
stateless rejection, and exits non-zero unless the status is `submitted`. `--encoding` is
`borsh-base64` (the default: base64 text, trimmed) or `borsh` (raw bytes); the same bytes
give the same outcome in either. A `borsh-base64` file that is not base64 fails locally with
`invalid base64 transaction encoding` before any RPC. (`committed` and `tx wait --hash
--after-block` are exercised by TRPC-007.)

### Preconditions
The shared node. `echo AAAA > /tmp/bad.b64; base64 -d /tmp/bad.b64 > /tmp/bad.bin; echo '!!!' > /tmp/notb64.txt`

### Steps
1. `tn tx submit-and-wait --url "$TN_URL" --file /tmp/bad.b64 --json; echo "exit=$?"`
2. `tn tx submit-and-wait --url "$TN_URL" --file /tmp/bad.bin --encoding borsh --json; echo "exit=$?"`
3. `tn tx submit-and-wait --url http://127.0.0.1:1 --file /tmp/bad.b64 --json; echo "exit=$?"`
4. `tn tx submit --url "$TN_URL" --file /tmp/bad.bin --encoding borsh --json; echo "exit=$?"`
5. `tn tx submit --url "$TN_URL" --file /tmp/notb64.txt --json; echo "exit=$?"`

### Success criteria
- Steps 1 and 2 print the same single object, `rejected` with `phase: stateless` (the node
  answers `Invalid params`), and exit non-zero.
- Step 3 prints `transport_error`, not `rejected`, and exits non-zero.
- Step 4 prints one object whose `status` is `rejected` and exits non-zero.
- Step 5 exits non-zero with `invalid base64 transaction encoding` and prints no JSON.

## TRPC-003 — Block-scoped account and proof reads, and account snapshots

### Expected
`account get` reports `present` (lossless base64 bytes plus the decoded native balance,
nonce and every program's actor state, by program id), `missing` or `decode_error`, together
with the `block_id` it was read at.
`account batch-get` reads every account at one block boundary. `--at-block N` pins the read.
`proof get` distinguishes a missing commitment (`proof: null`), an invalid commitment (a
local error before any RPC) and transport failure. `snapshot accounts --account-id …
--output PATH` writes a block-consistent `lgs-account-snapshot/1` JSON file for later
comparison.

### Preconditions
The shared node, and `CLOCK`. `NONE=11111111111111111111111111111111` is an id nobody wrote.

### Steps
1. `tn account get --url "$TN_URL" --account-id "$CLOCK" --json`
2. `tn account batch-get --url "$TN_URL" --account-id "$CLOCK" --account-id "$NONE" --json`
3. `tn proof get --url "$TN_URL" --commitment 00 --json; echo "exit=$?"; tn proof get --url "$TN_URL" --commitment "$(printf '0%.0s' {1..64})" --json`
4. `tn snapshot accounts --url "$TN_URL" --account-id "$CLOCK" --output /tmp/acc.json --json; jq '.format' /tmp/acc.json`

### Success criteria
- Step 1 reports `state: present` with `encoded` bytes, `balance`, `nonce`, an
  `actor_states` map (the clock program's state) and a `block_id`.
- Step 2 reports one top-level `block_id` for both entries, and `$NONE` reads
  `state: missing`.
- Step 3: the first fails locally (`expected 64 hex characters or base58 of 32 bytes`); the
  second returns `proof: null` with a `root`.
- Step 4 reports `account_count: 1` with a `block_id`, and the file's format is
  `lgs-account-snapshot/1`.

## TRPC-005 — Start a node from exactly a seeded state

### Expected
`state schema` names the accepted inputs (`lgs-state-snapshot/2` JSON, or a stopped node's
work directory), the state format version (`lez-v0.4`), the LEZ ref/commit and the seedable
fields (public: `key`, `balance`, optional `account_id`; private: `address`, `balance`).
`state seed` validates the snapshot, writes a state dir and reports the seed kind
(`config` for a snapshot, `home` for a node directory), LEZ commit, format version and
account counts. `start --state` builds genesis from exactly the snapshot: each public
account is funded by its initial signing key (the account id is derived from it), and the
network config's own supply actions are dropped. LEZ's built-in initial state (the dev
funder among it) is always present; that is not a leak. A stopped node's directory is copied
verbatim, so a node started from it resumes with its data, nonces and blocks.

### Preconditions
TNODE-002 and WALLET-001 (a project wallet to make a key in).

### Steps
1. Make a fresh account and read its key:
   `ID=$("$SCAFFOLD_BIN" -q wallet -- account new public | grep -o 'Public/[A-Za-z0-9]*' | cut -d/ -f2); K=$("$SCAFFOLD_BIN" -q wallet -- account get --account-id Public/$ID --keys | sed -n 's/^initial key //p')`
2. On an unseeded node (the shared one works): `tn account get --url "$TN_URL" --account-id "$ID" --json | jq -c '{state, balance}'`
3. `tn state schema --project "$P" --json`
4. `echo "{\"format\":\"lgs-state-snapshot/2\",\"public_accounts\":[{\"key\":\"$K\",\"balance\":4242,\"account_id\":\"$ID\"}],\"private_accounts\":[]}" > seed.json && tn state seed --project "$P" --input seed.json --output ./seeded --json`
5. `SJ=$(tn start --project "$P" --state ./seeded --json); SEEDED=$(echo "$SJ" | jq -r .rpc_url); NODE5=$(echo "$SJ" | jq -r .state_dir)`, then
   `for a in "$ID" 7VDm7YRPvimbZgCzuFqCGf6RwPsTV3XY5W9DzT71oain; do tn account get --url "$SEEDED" --account-id $a --json | jq -c '{state, balance}'; done`
6. `tn stop --node "$NODE5" --project "$P" --preserve-work-dir; tn state seed --project "$P" --input "$NODE5" --output ./resumed --json`, then start from `./resumed`, read `$ID` again and stop it.

### Success criteria
- Step 2 reads `missing`: without this control, step 5's balance proves nothing.
- Step 3 reports `lez-v0.4` and both accepted inputs. Step 4 writes `./seeded` with
  `seed_kind: config` and `public_account_count: 1` (a warning that the snapshot carries no
  `lez_commit` is expected).
- Step 5 reads `present` / 4242 for the seeded account and `present` for the dev funder.
- Step 6 reports `seed_kind: home`, and the resumed node reads `present` / 4242.

## TRPC-006 — Bad snapshots are rejected up front

### Expected
`state seed` rejects an unknown format with `format mismatch` (a version-1 state snapshot or
an account snapshot with a hint at what to use instead); a `public_accounts` entry with any
field other than `key`/`balance`/`account_id` with `storage schema mismatch` naming the
field; a `lez_commit` different from the project pin with `lez pin mismatch`; and an
undecodable key with `account decode error`. All exit non-zero before anything is created:
no output dir, no `seeds/seed-*` dir, no node.

### Preconditions
TNODE-001. No node needed.

### Steps
1. Seed each bad snapshot and print the first error line:
   ```bash
   H='"format":"lgs-state-snapshot/2"'; K=0021d1eb961bb1658bf95497a3727fffb7bf93c0f5bb186b1487a63aeef38636f2
   bad() { echo "$2" > /tmp/bad-seed.json; tn state seed --project "$P" --input /tmp/bad-seed.json --output ./rejected 2>&1 | grep -m1 -E 'mismatch|decode error'; echo "$1 exit=${PIPESTATUS[0]}"; }
   bad format  '{"format":"bogus/1"}'
   bad v1      '{"format":"lgs-state-snapshot/1","public_accounts":[]}'
   bad field   "{$H,\"public_accounts\":[{\"key\":\"$K\",\"balance\":1,\"nonce\":3}]}"
   bad pin     "{$H,\"lez_commit\":\"deadbeef\",\"public_accounts\":[{\"key\":\"$K\",\"balance\":1}]}"
   bad key     "{$H,\"public_accounts\":[{\"key\":\"zz\",\"balance\":1}]}"
   ```
2. `ls -d ./rejected "$P"/.scaffold/test-nodes/seeds/seed-* 2>&1`

### Success criteria
- In order: `format mismatch` with no hint; `format mismatch` explaining that version 1
  named accounts by id; `storage schema mismatch` naming `nonce`; `lez pin mismatch`;
  `account decode error … is not hex`. Every line ends in a non-zero exit.
- Step 2 finds neither `./rejected` nor any `seeds/seed-*` dir. (An existing `--output` dir
  is never removed.)

## TRPC-007 — A real wallet transaction is observed as committed, also after a database restart

### Expected
A test node on the wallet's port executes a real `wallet topup` (a dev funder
`auth-transfer send`). `blocks wait` then shows a block with `has_user_transactions: true`,
`transaction_count: 3` (the transfer plus the two system txs), and an `is_user: true` tx
whose hash equals the `Tx:` topup printed, and `tx wait --hash` reports it `committed` with
its block. After the node is stopped with
`--preserve-work-dir` and restarted with `--state <its dir>`, `tx wait --hash <old>
--after-block <b>` still reports `committed` with the original block, even when `<b>` is
later than the commit block: scaffold scans blocks when the node's `getTransaction` has no
answer. If a scanned block holds a privacy-preserving tx, the result is `timeout`, never a
stateful rejection.

### Preconditions
TNODE-002, plus BUILD-001 in the same project (wallet built, project wallet created).
Localnet stopped, so `[localnet].port` is free; `$PORT` is that port.

### Steps
1. `SJ=$(tn start --project "$P" --port "$PORT" --preserve-work-dir --json); URL=$(echo "$SJ" | jq -r .rpc_url); DIR=$(echo "$SJ" | jq -r .state_dir)`
2. `HEAD0=$(tn blocks head --url "$URL" --json | jq -r .block_id); ( cd "$P" && "$SCAFFOLD_BIN" wallet topup | grep Tx: )`
3. `tn blocks wait --url "$URL" --after "$HEAD0" --count 6 --timeout-sec 90 --json > /tmp/blocks.json; jq -c '.blocks[] | select(.has_user_transactions) | {block_id, transaction_count}' /tmp/blocks.json; jq '[.blocks[].fully_parsed] | all' /tmp/blocks.json`
4. `HASH=$(jq -r '[.blocks[].transactions[] | select(.is_user) | .hash][0]' /tmp/blocks.json); tn tx wait --url "$URL" --hash "$HASH" --after-block "$HEAD0" --json`
5. `tn stop --node "$DIR" --project "$P" --preserve-work-dir; SJ=$(tn start --project "$P" --state "$DIR" --json); URL2=$(echo "$SJ" | jq -r .rpc_url)`
6. `LATER=$(tn blocks head --url "$URL2" --json | jq -r .block_id); tn tx wait --url "$URL2" --hash "$HASH" --after-block "$LATER" --json`,
   then stop the resumed node and `rm -rf "$DIR"`.

### Success criteria
- `topup` exits 0. One block has 3 transactions including an `is_user` tx whose hash is the
  `Tx:` line's, and the `all` check over every block prints `true`.
- Step 4 prints `committed` with that block's `block_id` and a `timestamp`, and exits 0.
- Step 5's node resumes at the old height, and step 6 prints `committed` with the same
  `block_id` as step 4.

### Notes
If blocks keep coming but no user tx lands, r0vm is probably missing or the wrong version.
The wallet talks to the `sequencer_addr` in its config, so the node must be on that port; if
`topup` prints a sequencer-unreachable hint instead, that hint must name the configured
port. A user-tx block classified as clock-only, or `fully_parsed: false` on a plain public
tx, is a wire-format regression: this is the only scenario that checks the block parser
against a really executed transaction. A resumed node may or may not answer
`getTransaction` for old transactions; both must give `committed`.
