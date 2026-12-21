---
name: lez-template
description: Use when working inside a project scaffolded with the bare LEZ template (`lgs new` default — raw Rust + risc0 guest programs on LEZ v0.4, no framework). Identify by scaffold.toml with `framework.kind = "default"`, presence of `methods/guest/src/bin/*.rs`, and absence of `spel.toml`.
---

# Bare LEZ Template (`lgs new` Default)

This skill activates when the agent is working *inside* a project scaffolded with `lgs new <name>` (or `--template default`). The template is LEZ v0.4.1's own `examples/program_deployment`: a Rust workspace with risc0 guest programs and LEZ's example runners, taking LEZ's crates as git dependencies at the pinned commit. For driving the `lgs` CLI itself, use the `lgs-cli` skill.

## When to Use

Identify a default-template project by **all** of:

- `scaffold.toml` exists at the project root and its `framework.kind` is `default`.
- `methods/guest/src/bin/*.rs` exists — one file per risc0 guest program.
- The project has no `spel.toml` (that marks a spel project: use `spel-template`).

## Layout

```
<project>/
├── Cargo.toml          # workspace: the runners' crate, methods/, methods/guest; LEZ git deps at the pin
├── rust-toolchain.toml # LEZ's toolchain (1.98.1)
├── .env.local          # RUST_LOG, RISC0_DEV_MODE=1 for runners
├── .cargo/config.toml  # HOST_CC/HOST_CXX, as `lgs build` sets them: one build cache for lgs and cargo
├── scaffold.toml       # pins (LEZ, spel, basecamp), [localnet], [build]
├── src/
│   ├── lib.rs          # `program_deployment`: deploy_program, fee_paid_by, signer_at, …
│   └── bin/run_*.rs    # LEZ's example runners (host-side clients)
├── methods/
│   ├── build.rs        # embeds the guests (risc0-build)
│   └── guest/src/bin/<program>.rs
└── .scaffold/          # state, logs, wallet, localnet home — generated, do not hand-edit
```

The library is named `program_deployment` whatever the package is called, because the runners `use program_deployment::…`. Keep every LEZ git dependency on the `[repos.lez].pin` revision: the localnet and wallet are built from it, and a client built against another LEZ is refused (signatures are bound to the chain's zone).

## The Program Model (LEZ 0.4)

A program handles one message for one **actor**, `(account, program)`, and keeps its own state (an "actor state", a record) on each account it acts for. Programs are deployed through LEZ's `program_loader`: the deploy creates a header account whose address *is* the program id, plus 96 KiB code segments. Every deploy creates a new program at a new address; the address is not derived from the binary.

## Build

```bash
lgs build                 # setup (once), cargo build --workspace, then the guests
lgs build --guest local   # host risc0 toolchain: no Docker, not reproducible
```

Guests build in the pinned risc0 container by default (reproducible ImageIDs; needs Docker and `rzup install cargo-risczero 3.1.0`), into `target/riscv-guest-docker/riscv32im-risc0-zkvm-elf/docker/<program>.bin`. With `[build].guest = "local"` they land in `target/riscv-guest/example_program_deployment_methods/example_program_deployment_programs/riscv32im-risc0-zkvm-elf/release/<program>.bin`. Each build clears the other mode's tree, so deploy always ships the last build. `lgs doctor`'s `guest build` row names the active mode.

## Deploy

```bash
lgs deploy                         # every guest in methods/guest/src/bin
lgs deploy hello_world             # one program
lgs deploy --program-path <bin>    # any binary
lgs deploy --json                  # {"deploys":[{"status":"deployed","program":…,"program_id":…}, …]}
```

`lgs deploy` runs `spel deploy <bin> --fee-payer <project default account>` and prints each program's address as `program_id`. It records the latest address per program in `.scaffold/state/deployments.json`, which `run` hooks read (`SCAFFOLD_PROGRAM_ID_<name>`). The fee payer must be funded: `lgs wallet topup` (or `lgs run`, which tops up first). A failed program has `"status":"failed"` and an `error`; the exit code is non-zero if any failed.

`lgs spel -- program-info <address>` shows what is deployed there: ImageID, code segments, and whether this wallet can upgrade it.

## Example Runners

Each runner deploys the program it needs, then sends it a transaction. It takes the program binary(ies), the target account (bare base58 id, no `Public/` prefix) and a funded **payer** account. Runners open the wallet themselves, so export its home first (`lgs wallet` sets it for you; `cargo run` does not):

```bash
export LEE_WALLET_HOME_DIR="$(pwd)/.scaffold/wallet"
export RISC0_DEV_MODE=1   # prove the way the localnet verifies
export PAYER="$(sed -n 's|^default_address=Public/||p' .scaffold/state/wallet.state)"
export BIN=target/riscv-guest-docker/riscv32im-risc0-zkvm-elf/docker   # or the local path above

cargo run --bin run_hello_world -- "$BIN/hello_world.bin" <public_id> "$PAYER"
cargo run --bin run_hello_world_private -- "$BIN/hello_world.bin" <private_id> "$PAYER"
cargo run --bin run_hello_world_with_authorization -- "$BIN/hello_world_with_authorization.bin" <public_id> "$PAYER"
cargo run --bin run_hello_world_with_move_function -- "$BIN/hello_world_with_move_function.bin" "$PAYER" write-public <public_id> Hola
cargo run --bin run_hello_world_through_tail_call -- "$BIN/simple_tail_call.bin" "$BIN/hello_world.bin" <public_id> "$PAYER"
cargo run --bin run_hello_world_with_authorization_through_tail_call_with_pda -- \
  "$BIN/tail_call_with_pda.bin" "$BIN/hello_world_with_authorization.bin" "$PAYER"
```

Each prints `Deployed Program with {"program_id":"<address>"}` and the block its transaction landed in. Runners that continue from earlier state take that address as an extra argument (`--program-id` for `run_hello_world_with_move_function`); the usage comment at the top of each `src/bin/run_*.rs` is authoritative. They `unwrap()` their arguments: a malformed argument panics, which is the example code's choice.

A **private** execution pays its fee from the private account inside the proof, so fund it first: `lgs wallet topup --address Private/<private_id>`.

## Check the Result

```bash
lgs wallet -- account get --account-id Public/<id> --scope all
lgs wallet -- account sync-private
lgs wallet -- account get --account-id Private/<id> --scope all
```

Without `--scope all`, `account get` shows only the balance. With it, each program's record on the account is `Record of program <address>` followed by the record as hex (`486f6c61206d756e646f21` is `Hola mundo!`). A private account's state is the wallet's decrypted copy, which only `sync-private` updates: if the record is missing right after a run, the block had not landed (one every 2 s on the localnet) — sync and read again.

## Iteration Loop

1. Edit `methods/guest/src/bin/<program>.rs` (or add a file: one file = one program).
2. `lgs build`.
3. `lgs deploy <program>` — a new address each time; or `lgs run`, which skips the deploy when nothing changed.
4. Call it from a runner (`src/bin/run_<program>.rs`, built on `program_deployment::deploy_program` / `fee_paid_by`), or pass the address to one.
5. Read the record back with `account get --scope all`.

## Key Rules

- **One guest per `methods/guest/src/bin/<name>.rs`.** The basename is the program name `lgs deploy` recognises.
- **Keep LEZ dependencies on the pinned revision**, and the toolchain on LEZ's. Moving to a new LEZ means a new scaffold release (`lgs init` migrates the config; the code may need porting).
- **Program ids are deploy addresses**, not hashes of the binary. Read them from `lgs deploy` or `.scaffold/state/deployments.json`; after `lgs localnet reset` they are gone.
- **Export `LEE_WALLET_HOME_DIR` for direct `cargo run`**, or the runner opens `~/.lee/wallet` instead of the project wallet. If you set `LOGOS_SCAFFOLD_WALLET_PASSWORD`, export the same value as `LEE_WALLET_PASSWORD`.
- **Account ids are CLI arguments**, never hardcoded. Create them with `lgs wallet -- account new {public,private}`.
- **Don't add Qt / UI / QML deps.** UI work belongs in a separate Logos module project (see the `basecamp` skill).
- **Don't hand-edit `target/` or `.scaffold/`.**
- **Want messages, typed state and an IDL instead of raw guests?** Start a spel project (`lgs new <name> --template spel`; see `spel-template`).
