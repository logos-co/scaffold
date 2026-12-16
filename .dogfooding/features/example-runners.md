---
feature: example-runners
prefix: RUNNER
surface: cli
scenarios:
  - id: RUNNER-001
    title: Public runners deploy their program and write their data on chain
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 D6
    depends_on: [BUILD-001, LOCALNET-001, WALLET-001]
  - id: RUNNER-004
    title: A private runner's write is visible after sync-private
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 D6
    depends_on: [RUNNER-001]
  - id: RUNNER-005
    title: Tail-call and PDA runners land their writes through a second program
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 D6
    depends_on: [RUNNER-001]
retired: [RUNNER-002, RUNNER-003]
---

# Example runners

The default template ships LEZ's own `examples/program_deployment` clients
(`cargo run --bin run_*`). Each one deploys the program it needs through `program_loader`,
then sends it a transaction, with fees paid by a funded account. They are the final proof
that the toolchain works end to end: a client changes state through a program it deployed.
The template README's "Run the examples" is the user-facing version of this feature.
Related: [Deploy](deploy.md), [Wallet](wallet.md).

Common to every scenario here (in the project root, after `build`):

```bash
export LEE_WALLET_HOME_DIR="$PWD/.scaffold/wallet" RISC0_DEV_MODE=1
export PAYER="$(sed -n 's|^default_address=Public/||p' .scaffold/state/wallet.state)"
export BIN=target/riscv-guest/example_program_deployment_methods/example_program_deployment_programs/riscv32im-risc0-zkvm-elf/release   # [build].guest = "local"
# docker builds: export BIN=target/riscv-guest-docker/riscv32im-risc0-zkvm-elf/docker
acct() { "$SCAFFOLD_BIN" -q wallet -- account new "$1" | grep -o "$(tr a-z A-Z <<<"${1:0:1}")${1:1}/[A-Za-z0-9]*" | head -1 | cut -d/ -f2; }   # acct public → bare base58 id
record() { "$SCAFFOLD_BIN" -q wallet -- account get --account-id "$1" --scope all; }
```

- Runners take the bare base58 id; `wallet account get` needs `Public/<id>` or `Private/<id>`.
- `account get` without `--scope all` shows only the balance; with it, each program's record
  on the account is a `Record of program <address>` line followed by the record as hex
  (`486f6c61206d756e646f21` is `Hola mundo!`).
- A runner exits once its transaction is submitted; the write lands with a following block
  (every 2 s), so a read straight after it can show `Account is Uninitialized`. Read again a
  few seconds later before recording a failure.
- The payer is the project default (funded by `run` or `wallet topup`); a runner that cannot
  pay fails at its deploy.
- Upstream runners `unwrap()` their arguments: a missing or malformed argument panics with
  a backtrace. That is LEZ's example code, not a scaffold failure.
- The first `cargo run` compiles the clients (a few minutes).

## RUNNER-001 — Public runners deploy their program and write their data on chain

### Expected
`run_hello_world "$BIN/hello_world.bin" <A> "$PAYER"` and
`run_hello_world_with_move_function "$BIN/hello_world_with_move_function.bin" "$PAYER"
write-public <B> "<msg>"` each print `Deployed Program with {"program_id":"<address>"}`,
`Transaction is included in block <n>`, and exit 0. A's record from that program is `Hola
mundo!`, B's is the message.

### Preconditions
BUILD-001, LOCALNET-001, WALLET-001, and two fresh accounts: `A=$(acct public); B=$(acct public)`.

### Steps
1. `cargo run --bin run_hello_world -- "$BIN/hello_world.bin" "$A" "$PAYER"`
2. `cargo run --bin run_hello_world_with_move_function -- "$BIN/hello_world_with_move_function.bin" "$PAYER" write-public "$B" dogfood-test-message`
3. `record Public/$A; record Public/$B`
4. `cargo run --bin run_hello_world_with_authorization -- "$BIN/hello_world_with_authorization.bin" "$(acct public)" "$PAYER"`

### Success criteria
- Steps 1, 2 and 4 exit 0, each with its own `program_id` and an included block.
- Step 3: A has `Record of program <step 1's program_id>` with `486f6c61206d756e646f21`, B has
  one with the hex of `dogfood-test-message`.

## RUNNER-004 — A private runner's write is visible after sync-private

### Expected
A private execution pays its fee from the private account inside the proof, so the account
is funded first with `wallet topup --address Private/<P>` (a private transfer the wallet
proves in dev mode). `run_hello_world_private "$BIN/hello_world.bin" <P> "$PAYER"` then
deploys hello_world, proves the call locally and exits 0. After `account sync-private`,
`account get --scope all` on `Private/<P>` shows the record `486f6c61206d756e646f21`.

### Preconditions
RUNNER-001 and a fresh private account: `P=$(acct private)`.

### Steps
1. `grep -A1 'name = "risc0-zkvm"' Cargo.lock` (expect the provisioned `r0vm`'s version, 3.1.0)
2. `"$SCAFFOLD_BIN" wallet topup --address "Private/$P"`
3. `cargo run --bin run_hello_world_private -- "$BIN/hello_world.bin" "$P" "$PAYER"`
4. `"$SCAFFOLD_BIN" -q wallet -- account sync-private; record Private/$P`

### Success criteria
- Step 2 exits 0 with a `Tx:` line (no `RISC0_DEV_MODE` needed: topup sets it from
  `[localnet].risc0_dev_mode`).
- Step 3 exits 0 with a `program_id`.
- Step 4 shows a `Record of program <step 3's program_id>` with `486f6c61206d756e646f21`.

### Notes
The chain holds only a commitment for P; `account get` on a `Private/` ID reads the wallet's
local copy, which only `sync-private` updates, so a missing record right after the runner
means the block had not landed: sync and read again. Without `RISC0_DEV_MODE=1` the host
builds a real proof (minutes and many GB of RAM). Skipping step 2 makes step 3 fail at
proving, because the private account cannot pay its fee.

## RUNNER-005 — Tail-call and PDA runners land their writes through a second program

### Expected
The tail-call runners deploy a caller and its callee from the two binaries they are given.
`run_hello_world_through_tail_call` writes `Hello from tail call` to a fresh account;
`run_hello_world_with_authorization_through_tail_call_with_pda` prints `The program derived
account id is: <id>` and lands its write on that PDA. Both exit 0.

### Preconditions
RUNNER-001 and a fresh account: `T=$(acct public)`.

### Steps
1. `cargo run --bin run_hello_world_through_tail_call -- "$BIN/simple_tail_call.bin" "$BIN/hello_world.bin" "$T" "$PAYER"`
2. `record Public/$T`
3. `cargo run --bin run_hello_world_with_authorization_through_tail_call_with_pda -- "$BIN/tail_call_with_pda.bin" "$BIN/hello_world_with_authorization.bin" "$PAYER"`

### Success criteria
- Step 1 exits 0, and step 2 shows the hex of `Hello from tail call`
  (`48656c6c6f2066726f6d207461696c2063616c6c`).
- Step 3 exits 0 and prints the PDA and an included block.
