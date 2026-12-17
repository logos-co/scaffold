---
feature: deploy
prefix: DEPLOY
surface: cli
scenarios:
  - id: DEPLOY-001
    title: Deploy all discovered programs
    priority: P0
    provenance: documented
    source: DOGFOODING.md@740e5e9 D1
    depends_on: [BUILD-002, LOCALNET-001]
  - id: DEPLOY-002
    title: Deploy one program by name or path, with JSON output
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 D3
    depends_on: [DEPLOY-001]
  - id: DEPLOY-005
    title: Unknown program or missing binaries give an actionable error
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 D3
    depends_on: [DEPLOY-001]
  - id: DEPLOY-006
    title: Unreachable sequencer fails fast with a hint
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 D3
    depends_on: [DEPLOY-001]
  - id: DEPLOY-007
    title: Deploy ranks only the owned docker artefact first
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 D8
    depends_on: [DEPLOY-001]
retired: [DEPLOY-003, DEPLOY-004, DEPLOY-008]
---

# Deploy

`deploy` finds guest binaries for the programs in `methods/guest/src/bin/*.rs`
(`guest/src/bin/*.rs` in a spel project) and puts each on chain with the vendored
`spel deploy <binary> --fee-payer <default account>`, which uploads it through LEZ's
`program_loader` and waits for every transaction. For each program it prints `program_id`:
the program's on-chain address (its header account, base58), also recorded in
`.scaffold/state/deployments.json`. Discovery ranks the deterministic `docker/` artefact first
(only in the root the project kind owns), then `release/`, then debug. Related:
[Setup and build](setup-and-build.md), [Run pipeline](run-pipeline.md),
[Example runners](example-runners.md).

BUILD-002 is the build these scenarios expect. On a host without Docker, BUILD-005's local
build stands in: every `docker/` path below then reads `target/riscv-guest/…/release/`, and
the report says so. Deploys are paid by the default account, so WALLET-002's topup (or a
`run`) must have funded it.

## DEPLOY-001 — Deploy all discovered programs

### Expected
Bare `deploy` deploys every discovered program and prints `OK  <program> deployed` and
`program_id: <address>` for each, then a summary with zero failures. The echoed
`spel deploy <path> --fee-payer Public/<default> --no-save` names the
`target/riscv-guest-docker/.../docker/` artefact after a default build. Every address is in
`.scaffold/state/deployments.json`, and each is a real program on chain.

### Preconditions
BUILD-002, LOCALNET-001, and a funded default account (WALLET-002).

### Steps
1. `"$SCAFFOLD_BIN" deploy; "$SCAFFOLD_BIN" localnet status --json | jq .ready`
2. `jq . .scaffold/state/deployments.json`
3. `"$SCAFFOLD_BIN" spel -- --program "$(jq -r .hello_world .scaffold/state/deployments.json)" program-info`

### Success criteria
- Exit 0, one `OK` line and one `program_id:` line per program, and `Failed: 0`.
- Localnet is still ready afterwards.
- Step 2 maps every program name to the address step 1 printed.
- Step 3 shows a deployed program (a header with an image ID) at that address.

### Notes
Each deploy creates a header account and one segment account per 96 KiB of program in the
project wallet; `wallet list` grows accordingly.

## DEPLOY-002 — Deploy one program by name or path, with JSON output

### Expected
`deploy <name>` deploys only that program. `deploy --program-path <bin>` prints a human `OK`
line with the path. With `--json`, stdout is JSON only, with no command echoes:
`{"deploys":[…]}` on every path, `--program-path` included. Each entry is
`{"status":"deployed","program":…,"program_id":…}`; absent fields are omitted, not `null`. A
failed entry carries `error` instead of `program_id`, the exit code is then non-zero, and the
JSON is still printed.

### Preconditions
DEPLOY-001.

### Steps
1. `"$SCAFFOLD_BIN" deploy hello_world`
2. `"$SCAFFOLD_BIN" deploy hello_world --json | jq -e '.deploys | length == 1 and (.[0] | .status == "deployed" and .program and .program_id and (has("tx")|not))'`
3. `BIN=$(find target/riscv-guest-docker target/riscv-guest -name hello_world.bin | head -1); "$SCAFFOLD_BIN" deploy --program-path "$BIN"`
4. `"$SCAFFOLD_BIN" deploy --program-path "$BIN" --json | jq -e '.deploys[0] | .status == "deployed" and .program_id'`

### Success criteria
- Step 1 prints exactly one `OK  hello_world deployed` line, a `program_id:`, and a
  `Summary:` with `Succeeded: 1`, `Failed: 0`. Each deploy is a new program at a new address.
- Step 3 prints a human `OK` line naming `$BIN`.
- Steps 2 and 4 parse as pure JSON and the `jq -e` checks exit 0. (A bare `deploy --json`
  has the same shape with one entry per program; BUILD-004 uses it.)

## DEPLOY-005 — Unknown program or missing binaries give an actionable error

### Expected
`deploy <unknown>` fails and lists the discovered program names. With no guest artefacts,
`deploy` fails, points back to `logos-scaffold build`, and lists the searched roots in order:
`target/riscv-guest-docker`, `target/riscv-guest`, `methods/target`, `guest/target`.

### Preconditions
DEPLOY-001 with localnet up.

### Steps
1. `"$SCAFFOLD_BIN" deploy nonexistent_program; echo "exit=$?"`
2. Move the artefacts away instead of deleting them, so nothing has to be rebuilt:
   `mkdir /tmp/guest-bak && mv target/riscv-guest-docker target/riscv-guest /tmp/guest-bak/ 2>/dev/null; "$SCAFFOLD_BIN" deploy; echo "exit=$?"; mv /tmp/guest-bak/* target/`

### Success criteria
- Step 1 exits non-zero, and the output lists `hello_world` among the available programs.
- Step 2 exits non-zero with ``missing binary `hello_world.bin` (searched: …)`` naming all
  four roots in that order, suggests `build`, and summarizes `Succeeded: 0`.

## DEPLOY-006 — Unreachable sequencer fails fast with a hint

### Expected
Before deploying, `deploy` probes the sequencer over RPC (`getLastBlockId`) at the address
the wallet itself targets: `sequencer.sequencer_addr` in the wallet config. With nothing
listening (refused) and with an unrouted address (blackholed), it fails in about a second
with a sequencer-unavailable hint naming that address. It never falls through to a vague
error or a long hang.

### Preconditions
DEPLOY-001. Back up `.scaffold/wallet/wallet_config.json`.

### Steps
1. `"$SCAFFOLD_BIN" localnet stop; "$SCAFFOLD_BIN" deploy; echo "exit=$?"`
2. `curl -m 3 http://10.255.255.1:3040; echo "curl=$?"`
3. Set `sequencer.sequencer_addr` to `http://10.255.255.1:3040`, run
   `time "$SCAFFOLD_BIN" deploy; echo "exit=$?"`, restore the config, and
   `"$SCAFFOLD_BIN" localnet start`.

### Success criteria
- Step 1 exits non-zero at once with `cannot deploy programs: …` and `sequencer appears
  unavailable at http://127.0.0.1:<port>` plus ``Run `logos-scaffold localnet start`.``
- Step 3 exits non-zero in a few seconds, and its hint names `http://10.255.255.1:3040`. A
  hint naming `127.0.0.1:<[localnet].port>` means scaffold probed the default port instead of
  the wallet's target.
- No `reachability probe failed …; continuing` line appears.

### Notes
Step 2 must time out (`curl=28`). A sandbox that refuses the address at once makes step 3's
timing pass for the wrong reason: note it in the report. The probe tells "refused or
unreachable" from "something answered". It does not verify that the responder is this
project's sequencer, so a foreign process on the configured port suppresses the hint.

## DEPLOY-007 — Deploy ranks only the owned docker artefact first

### Expected
A `docker/` artefact under `target/riscv-guest-docker` (the root a `default` project owns)
outranks `release/`. One under `guest/target/` (the root a spel project owns, not this one)
never does: `deploy` ships the owned artefact and prints `note: ignoring
…/guest/target/…/docker/hello_world.bin` on stderr.

### Preconditions
DEPLOY-001.

### Steps
1. `mkdir -p guest/target/riscv32im-risc0-zkvm-elf/docker && cp <another program>.bin guest/target/riscv32im-risc0-zkvm-elf/docker/hello_world.bin`
2. `"$SCAFFOLD_BIN" deploy hello_world 2>&1 | grep -E 'spel deploy|note: ignoring'; rm -rf guest`
3. Only after a local build (no `target/riscv-guest-docker`): copy the `release/`
   `hello_world.bin` into `target/riscv-guest-docker/riscv32im-risc0-zkvm-elf/docker/`, run
   `"$SCAFFOLD_BIN" deploy hello_world 2>&1 | grep 'spel deploy'`, then remove
   `target/riscv-guest-docker`.

### Success criteria
- Step 2: the echoed `spel deploy` path is the project's own build
  (`target/riscv-guest-docker/…/docker/` or `target/riscv-guest/…/release/`), and the `note:
  ignoring` line names the planted file.
- Step 3: the echoed path is the `docker/` copy.

### Notes
`lgs build` never clears another kind's root, so a planted or left-over ELF there would win
every later deploy if it were ranked. After a docker build, DEPLOY-001's echoed path already
shows the `docker/` ranking and step 3 is redundant.
