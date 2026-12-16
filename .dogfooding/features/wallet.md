---
feature: wallet
prefix: WALLET
surface: cli
scenarios:
  - id: WALLET-001
    title: Top up the default wallet without an address
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 D1
    depends_on: [BUILD-001, LOCALNET-001]
  - id: WALLET-002
    title: List accounts and pass raw commands through to the project wallet
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 D4
    depends_on: [BUILD-001, LOCALNET-001]
  - id: WALLET-003
    title: Set the project default address and reject bad addresses
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 D4
    depends_on: [WALLET-002]
  - id: WALLET-004
    title: Topup dry run, and topup follows the wallet's configured sequencer
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 D4
    depends_on: [WALLET-001]
  - id: WALLET-007
    title: Wallet password override
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 D4
    depends_on: [WALLET-001]
retired: [WALLET-005, WALLET-006, WALLET-008]
---

# Wallet

The wallet is the LEZ-local `<lez>/target/release/wallet`, always run with the project wallet
home `.scaffold/wallet` (exported as `LEE_WALLET_HOME_DIR`) and the project wallet password
(`LEE_WALLET_PASSWORD`: `LOGOS_SCAFFOLD_WALLET_PASSWORD`, or empty for the unencrypted local
dev wallet, so no command prompts). No global `wallet` install is needed. `setup` imports
the localnet's genesis-funded dev funder key and creates the project default account, which
lives in `.scaffold/state/wallet.state`. Commands that query or submit need a running
sequencer. Related: [Setup and build](setup-and-build.md),
[Example runners](example-runners.md), [Run pipeline](run-pipeline.md).

## WALLET-001 — Top up the default wallet without an address

### Expected
`wallet topup` with no address funds the project default with a transfer from the dev
funder: it runs `wallet auth-transfer send --from Public/<funder> --to <default> --amount
10000000000`, waits for the transaction to land, prints `wallet topup complete` with the
address, method (`dev funder transfer`) and `Tx:` hash, and exits 0. Repeating it tops up
again. `.scaffold/state/wallet.state` has a `default_address=` that the wallet lists.

### Preconditions
BUILD-001 and LOCALNET-001.

### Steps
1. `"$SCAFFOLD_BIN" wallet topup`
2. `grep default_address .scaffold/state/wallet.state; "$SCAFFOLD_BIN" wallet -- account list`
3. `"$SCAFFOLD_BIN" wallet -- account get --account-id <default>` (the `default_address` value)

### Success criteria
- Step 1 exits 0 with a `Tx:` line, and no "no destination configured" message.
- Step 2: the default address is one of the listed accounts (alongside the dev funder).
- Step 3 shows a balance of at least 10000000000.

### Notes
A topup lands with the next block (every 2 s on the localnet), so it takes seconds.

## WALLET-002 — List accounts and pass raw commands through to the project wallet

### Expected
`wallet list` (and `--long`, `--json`) lists the accounts in the project wallet home.
`wallet -- <args>` forwards the raw arguments to the LEZ-local wallet binary with the project
wallet home and password set. It requires the literal `--`, and it needs no `wallet` on
`PATH`.

### Preconditions
BUILD-001 and LOCALNET-001.

### Steps
1. `"$SCAFFOLD_BIN" wallet list; "$SCAFFOLD_BIN" wallet list --long`
2. `"$SCAFFOLD_BIN" wallet list --json | jq .accounts`
3. `"$SCAFFOLD_BIN" wallet -- check-health; "$SCAFFOLD_BIN" wallet -- account list; ls .scaffold/wallet`
4. `"$SCAFFOLD_BIN" wallet account list; echo "exit=$?"` (no `--`)
5. `W="$("$SCAFFOLD_BIN" test-node pins --json | jq -r .lez_checkout)/target/release/wallet"; mv "$W" "$W.off"; "$SCAFFOLD_BIN" wallet list; echo "exit=$?"; mv "$W.off" "$W"`

### Success criteria
- Step 1 lists at least the default `Public/<id>` account and the dev funder; `--long` adds
  balances.
- Step 2 is pure JSON with no command echoes, and `.accounts` holds exactly the account
  lines, not wallet bookkeeping lines.
- Step 3: both commands exit 0 without a password prompt, the list shows the same accounts
  as step 1 (not a `~/.lee/wallet` set), and `.scaffold/wallet` holds account storage, not
  only `wallet_config.json` (a lone config means storage silently went elsewhere).
- Step 4 is rejected by argument parsing; nothing is forwarded to the wallet.
- Step 5 fails with `missing wallet binary at <lez>/target/release/wallet. Run
  \`logos-scaffold setup\`.`

## WALLET-003 — Set the project default address and reject bad addresses

### Expected
`wallet default set <addr>` and `wallet default set --address <addr>` both persist the
normalized address as the project default; a bare base58 id is accepted. A malformed address
is rejected with an `Accepted formats` hint. Passing both a positional address and
`--address` is a clear usage error.

### Preconditions
WALLET-002. Create a second account: `"$SCAFFOLD_BIN" wallet -- account new public`. Note
the current default to restore it.

### Steps
1. `"$SCAFFOLD_BIN" wallet default set Public/<new-id> && grep default_address .scaffold/state/wallet.state`
2. `"$SCAFFOLD_BIN" wallet default set --address Public/<original-id> && grep default_address .scaffold/state/wallet.state`
3. `"$SCAFFOLD_BIN" wallet default set not-an-address; echo "exit=$?"`
4. `"$SCAFFOLD_BIN" wallet topup Public/abc --address Public/def; echo "exit=$?"`

### Success criteria
- After steps 1 and 2 the state file holds the address just set.
- Step 3 exits non-zero and mentions `Accepted formats`. Step 4 exits non-zero with `provide
  address either as positional argument or \`--address\`, not both`.

## WALLET-004 — Topup dry run, and topup follows the wallet's configured sequencer

### Expected
`wallet topup --dry-run` prints the transfer command it would run and submits nothing;
`--json` gives one object. Topup targets the sequencer the wallet config names
(`sequencer.sequencer_addr` in `wallet_config.json`), and falls back to
`127.0.0.1:<[localnet].port>` only when the config names none. When the transfer fails
because that sequencer is down, topup adds the sequencer-unavailable hint naming the
configured address.

### Preconditions
WALLET-001. Back up `.scaffold/wallet/wallet_config.json`.

### Steps
1. `"$SCAFFOLD_BIN" wallet topup --dry-run`
2. `"$SCAFFOLD_BIN" wallet topup --dry-run --json | jq -e '.status == "dry_run" and .address and .network'`
3. Set `sequencer.sequencer_addr` to `http://127.0.0.1:3999` (a closed port), then
   `"$SCAFFOLD_BIN" wallet topup --dry-run | grep 'planned network'; "$SCAFFOLD_BIN" wallet topup; echo "exit=$?"`.
   Restore the config.

### Success criteria
- Step 1 shows an `auth-transfer send` command line, a `planned method: dev funder
  transfer` line and a `planned network:` line naming the local sequencer. Step 2 is a single
  JSON object with no `$ <cmd>` echoes, and `jq -e` exits 0.
- Step 3: the `planned network:` line names `http://127.0.0.1:3999`, and the real topup exits
  non-zero with `sequencer appears unavailable at http://127.0.0.1:3999`.

### Notes
Topup has no reachability preflight. Against a refused port it fails at once; against an
unrouted (blackholed) address it first waits out the wallet's own timeout, so don't use one
here.

## WALLET-007 — Wallet password override

### Expected
Every wallet scaffold runs (`doctor`'s health check, `topup`, `setup`, `wallet --`, `spel --`,
`deploy` through spel) gets `LEE_WALLET_PASSWORD` set: `LOGOS_SCAFFOLD_WALLET_PASSWORD` when
it is set, else empty (the unencrypted local dev wallet). The dry run does not show it.

### Preconditions
WALLET-001, and localnet running. No other scaffold command may run in this cache while the
wallet binary is wrapped.

### Steps
1. Wrap the wallet binary so its password is recorded:
   ```bash
   W="$("$SCAFFOLD_BIN" test-node pins --json | jq -r .lez_checkout)/target/release/wallet"
   mv "$W" "$W.real"; trap 'mv "$W.real" "$W"' EXIT
   printf '#!/bin/bash\necho "args=$* pw=[${LEE_WALLET_PASSWORD-unset}]" >> /tmp/wallet-pw.log; exec %s.real "$@"\n' "$W" > "$W"; chmod +x "$W"
   ```
2. `LOGOS_SCAFFOLD_WALLET_PASSWORD=custom-pw "$SCAFFOLD_BIN" wallet -- --version >/dev/null; env -u LOGOS_SCAFFOLD_WALLET_PASSWORD "$SCAFFOLD_BIN" doctor >/dev/null; cat /tmp/wallet-pw.log`
3. `mv "$W.real" "$W"; trap - EXIT`

### Success criteria
- The log has `pw=[custom-pw]` for the first command, and `pw=[]` (set, empty) for the
  second's `check-health` (doctor's `--version` probe opens no wallet and may show `unset`).
