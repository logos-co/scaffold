# logos-scaffold

The command-line toolkit for building, running, and deploying Logos programs
against a local execution zone.

> **Use `lgs`.** `cargo install logos-scaffold` installs the same command under
> two names, `logos-scaffold` and the short **`lgs`**. Everything here, every
> `--help` and every hint the CLI prints uses `lgs`, and Tab completion works
> for both. Typing the long name in a terminal shows a one-time tip about `lgs`
> (`-q` / `LOGOS_SCAFFOLD_QUIET=1` silences it).

[![crates.io](https://img.shields.io/crates/v/logos-scaffold.svg)](https://crates.io/crates/logos-scaffold)
[![docs.rs](https://img.shields.io/docsrs/logos-scaffold)](https://docs.rs/logos-scaffold)
[![CI](https://img.shields.io/github/actions/workflow/status/logos-co/scaffold/ci.yml?branch=master&label=CI)](https://github.com/logos-co/scaffold/actions/workflows/ci.yml)
[![license](https://img.shields.io/crates/l/logos-scaffold.svg)](#license)

**[Quick start](#quick-start)** | [Commands](docs/commands.md) | [Configuration](docs/configuration.md) | [Contributing](CONTRIBUTING.md) | [Security](SECURITY.md)

## Quick start

```bash
cargo install logos-scaffold
lgs new my-app --template spel
cd my-app
lgs run
lgs wallet -- check-health   # confirm wallet + localnet after the first pipeline
```

For a bare LEZ project with no framework macros, drop the flag:
`lgs new my-app`.

`lgs run` builds your project, starts a local sequencer, funds a wallet, and
deploys your programs. That is the whole inner loop in one command.

```console
$ lgs run
[1/4] Building...
[2/4] Ensuring localnet...
localnet ready (sequencer pid=<pid>)
[3/4] Topping up wallet...
wallet topup complete
  Address: Public/<your default account>
  Method: dev funder transfer (10000000000)
  Network: local sequencer (http://127.0.0.1:3040)
  Tx: <hash>
[4/4] Deploying programs...
OK  my_app deployed
  Binary: <project>/guest/target/riscv32im-risc0-zkvm-elf/docker/my_app.bin
  program_id: <address>
Summary:
  Succeeded: 1
  Failed: 0
  Results:
    my_app: deployed

Deployed programs:
  my_app
    program_id: <address>
    Binary: <project>/guest/target/riscv32im-risc0-zkvm-elf/docker/my_app.bin

Sequencer: http://127.0.0.1:3040
```

Step labels above are exactly what the CLI prints; the values in angle
brackets are yours.

The first run compiles the LEZ toolchain from source, so expect it to take a
while. Every run after that reuses a running localnet and skips deploy when
nothing changed. If a step fails, `lgs doctor` reports what is missing.

## What you get

- `lgs run` chains build (and, for spel projects, the IDL), localnet, wallet topup, and deploy into one command. Add `--watch` to re-run it on every file change.
- `lgs localnet` gives each project one long-lived sequencer. It is daemonized, so closing the terminal does not kill it, and its status tells a managed process apart from a stale one or a foreign listener.
- `lgs test-node` spins up throwaway sequencers for integration tests. Each gets its own port, database, and state, so tests run in parallel without colliding.
- `lgs basecamp` builds your project's Logos modules and launches them in clean-slate desktop profiles.

Full surface: [docs/commands.md](docs/commands.md).

> [!NOTE]
> Coming from Foundry or Anchor? `lgs new` is `forge init` / `anchor init`.
> `lgs localnet start` is `anvil` / `solana-test-validator`. `lgs deploy` is
> `forge script --broadcast` / `anchor deploy`. The difference is `lgs run`,
> which chains that whole sequence for you.

## Prerequisites

Every command needs these:

- `git`, `rustc`, `cargo` (Rust 1.85 or newer)
- Unix process helpers: `lsof`, `ps`, `kill`
- `pkg-config` and the PCSC development headers, which the LEZ wallet links
  against for keycard support. On Debian/Ubuntu:
  `sudo apt install pkgconf libpcsclite-dev` (Fedora: `pkgconf pcsc-lite-devel`,
  Arch: `pkgconf pcsclite`). Without them `setup` fails building the wallet with
  `Could not find a PCSC library`.

Some workflows need more:

- risc0's `r0vm` 3.1.0 (the version LEZ v0.4.1 links), for executing and
  proving programs: `curl -L https://risczero.com/install | bash && rzup install r0vm 3.1.0`
- Docker and `cargo-risczero`, for the default reproducible guest build
  (`[build].guest = "docker"`). Set `[build].guest = "local"` to use your host
  toolchain instead — no container runtime, but the `program_id` it produces
  is not portable across machines — see
  [docs/configuration.md](docs/configuration.md#build--guest-program-build-strategy)
- For `--template spel` projects, risc0's `cargo-risczero`, which `make build`
  uses to produce the reproducible guest binary:
  `rzup install cargo-risczero 3.1.0`
- `nix` with flakes enabled, for `basecamp` subcommands

Run `lgs doctor` to check all of this at once. Add `--json` for CI.

## Install

From crates.io:

```bash
cargo install logos-scaffold
```

From a clone:

```bash
cargo install --path .
```

Either way you get two binaries on your PATH, `logos-scaffold` and its short
name `lgs`. They are the same command; the docs, `--help` and every hint use
`lgs`. Check with `lgs --version`.

### Tab completion

Tab completion works without setup: the first time you run `lgs` in a
terminal, it installs completions for your shell (bash, zsh or fish) in a
directory under your home that the shell already loads them from, and
refreshes them after every upgrade. Open a new terminal, type `lgs ` and press
Tab.

If your shell has no such place in your home (zsh without oh-my-zsh, for
example), `lgs` says so once. Then run:

```bash
lgs completions install            # may use a shared dir (Homebrew) or add a block to ~/.zshrc / ~/.bashrc
lgs completions install --dry-run  # show what it would change
```

Set `LOGOS_SCAFFOLD_NO_AUTO_COMPLETIONS=1` to keep `lgs` from installing
anything; `lgs completions <bash|zsh|fish>` prints the script to install it
yourself. Completions cover both `lgs` and `logos-scaffold`.

## Everyday commands

Every command works under both binary names. See
[docs/commands.md](docs/commands.md) for the full surface and the exact
semantics of each one.

| Command | What it does |
|---|---|
| `lgs new <name>` | Create a project from a template (`create` is an alias) |
| `lgs init` | Add scaffold to an existing project, or migrate an older one |
| `lgs setup` | Sync pinned dependencies and build project-local binaries |
| `lgs build` | Build the workspace and guest programs (`--guest local` for a faster, Docker-free, non-reproducible guest build) |
| `lgs deploy` | Deploy guest programs to the running localnet |
| `lgs localnet` | Start, stop, inspect, or reset the local sequencer |
| `lgs run` | Chain the whole loop: build, IDL, localnet, topup, deploy |
| `lgs test-node` | Manage isolated sequencers for integration tests |
| `lgs wallet` | List accounts, top up, set the project default |
| `lgs basecamp` | Build and launch Logos desktop profiles |
| `lgs tui` | Terminal dashboard: localnet, wallet, and programs at a glance, with one key per command |
| `lgs doctor` | Report what is missing or misconfigured |
| `lgs report` | Build a redacted diagnostics bundle for a GitHub issue |

### Step-by-step (optional)

Use these when debugging a single phase or learning what `run` orchestrates:

```bash
lgs setup
lgs localnet start
lgs build
lgs deploy
lgs wallet topup
```

### Adopt scaffold in an existing project

If you already have a Rust/LEZ project, add scaffold to it without
regenerating:

```bash
cd my-existing-project
lgs init
lgs setup
```

`init` only writes `scaffold.toml` and creates `.scaffold/` directories. It
does not touch your `Cargo.toml` or `src/`. Edit `scaffold.toml` if you need
non-default framework settings, for example `kind = "spel"`.

### Move a project onto a new scaffold release

Each scaffold release supports one release stack (see
[Supported releases](#supported-releases)), and `scaffold.toml`'s schema
version moves with it. A project made by the previous scaffold fails every
command with an error pointing at `init`, which migrates it in place:

```bash
cd my-existing-project
lgs init    # re-pins LEZ, spel and basecamp to this release's stack; writes scaffold.toml.bak
lgs setup   # builds the new pins
```

Comments and unrelated settings are kept. Pins on a fork are left alone, with
a hint. `init` migrates the previous schema only: a project from an older
scaffold has to go through that scaffold's `init` first.

`init` moves the configuration, not your code. If the project's `Cargo.toml`
still depends on the old LEZ, `init` and `lgs doctor` (`project code targets
the LEZ pin`) say so: port the programs and clients to the new LEZ (its
`examples/program_deployment` is the reference) or move them into a fresh
`lgs new` project, then start from a clean chain and wallet with
`lgs localnet reset --reset-wallet --yes`.

## Configuration

`lgs run` works with no configuration. To add post-deploy hooks, named
profiles, watch-mode filters, or to skip scaffold's deploy or topup step, see
[docs/configuration.md](docs/configuration.md).

## Using scaffold as a Rust library

Everything the CLI does is also exposed as a typed Rust API under
`logos_scaffold::api`, so tests and dev tooling can drive scaffold-managed
projects (setup, localnet lifecycle, wallet top-ups, deploys, diagnostics)
without shelling out to `lgs` and parsing text:

```rust
use logos_scaffold::api::{LocalnetStartOptions, Project};

let project = Project::open("/path/to/my-app")?;
let node = project.localnet_start(&LocalnetStartOptions::default())?;
println!("sequencer pid={} rpc={}", node.pid(), node.rpc_url());
node.stop()?;
```

See the [`api` module rustdoc](https://docs.rs/logos-scaffold) for the full
surface, typed result models, and categorized errors.

## SPEL

For a developer experience closer to Anchor on Solana, use the
[SPEL](https://github.com/logos-co/spel) template:

```bash
lgs new my-app --template spel
```

Scaffold clones and builds the pinned `spel` CLI itself, the same way it
bootstraps LEZ — you do not install it separately, and a `spel` that happens
to be on your `PATH` is ignored in favour of the pin.

SPEL generates an IDL from your program's core crate (its message, state and
event types) and gives you a typed CLI that encodes messages, signs, sends,
inspects actor state and deploys. `lgs new --template spel` runs `spel init`
and layers scaffold's `scaffold.toml` and AI skills on top, so `lgs run`,
`lgs build idl` and `lgs doctor` work against the result.

See the [SPEL docs](https://github.com/logos-co/spel/tree/main/docs) for the
framework itself, and `skills/spel-template/` here for the scaffold-side
workflow.

## Troubleshooting

If `localnet start` fails, read the sequencer log:

```bash
lgs localnet logs --tail 200
```

If status reports `ownership: foreign`, another process holds
`127.0.0.1:3040`. Stop it before starting scaffold's localnet.

A restart replays the whole chain before the sequencer answers (LEZ's
standalone mode keeps no finalized snapshot), so it takes longer the longer the
localnet has run: minutes after an hour. `localnet start` waits as long as the
replay makes progress. If you don't need the history, `lgs localnet reset --yes`
starts a fresh chain (redeploy afterwards).

If status reports stale state, cycle it:

```bash
lgs localnet stop
lgs localnet start
```

For tooling and CI, every diagnostic has a machine-readable form:

```bash
lgs localnet status --json
lgs doctor --json
lgs report --tail 500
```

## Platform and scope

The CLI is Unix-only. Localnet and process/port detection rely on `lsof`, `ps`,
and `kill`.

The local chain is LEZ's standalone sequencer: its settlement to Logos
Blockchain (Bedrock) is mocked, so you need no blockchain node, indexer or
Docker to develop against it.

## Supported releases

Each scaffold release supports exactly one release of everything it drives,
and nothing older:

| Component | Release |
|---|---|
| [LEZ](https://github.com/logos-blockchain/logos-execution-zone/) | `v0.4.1` (on Logos Blockchain 0.4) |
| [SPEL](https://github.com/logos-co/spel) | `v0.8.1` (vendors LEZ `v0.4.1`) |
| [Basecamp](https://github.com/logos-co/logos-basecamp) | `0.4.2`, with the `lgpm` it locks |
| risc0 `r0vm` / `cargo-risczero` | `3.1.0` |

`lgs doctor` checks a project against these pins.

## Example runs

A project created from the default template ships example client binaries.
From that project's root, run them directly, without passing `.bin` paths:

```bash
cargo run --bin run_hello_world -- <public_account_id>
cargo run --bin run_hello_world_private -- <private_account_id>
cargo run --bin run_hello_world_with_authorization -- <public_account_id>
cargo run --bin run_hello_world_with_move_function -- write-public <public_account_id> <text>
cargo run --bin run_hello_world_through_tail_call -- <public_account_id>
cargo run --bin run_hello_world_through_tail_call_private -- <private_account_id>
cargo run --bin run_hello_world_with_authorization_through_tail_call_with_pda
```

Each runner prints `verification hint:` lines with the wallet commands that
show its write. A public account is read with
`lgs wallet -- account get --account-id Public/<id>`. A private account is
read from the wallet's own decrypted copy, so sync first:

```bash
lgs wallet -- account sync-private
lgs wallet -- account get --account-id Private/<id>
```

After `run_hello_world_private`, `data` is the hex of `Hola mundo!`. The
generated project's `README.md` describes the checks in full.

To point at custom binaries:

```bash
export EXAMPLE_PROGRAMS_BUILD_DIR=$(pwd)/target/riscv-guest/example_program_deployment_methods/example_program_deployment_programs/riscv32im-risc0-zkvm-elf/release
cargo run --bin run_hello_world -- --program-path "$EXAMPLE_PROGRAMS_BUILD_DIR/hello_world.bin" <public_account_id>
cargo run --bin run_hello_world_through_tail_call_private -- --simple-tail-call-path "$EXAMPLE_PROGRAMS_BUILD_DIR/simple_tail_call.bin" --hello-world-path "$EXAMPLE_PROGRAMS_BUILD_DIR/hello_world.bin" <private_account_id>
```

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) first. It states who this project
prioritizes and what a PR needs before review. Contributors will also want
[AGENTS.md](AGENTS.md), the [FURPS+ requirements](FURPS.md), the
[architecture decision records](ADR.md), and the
[dogfooding specification](.dogfooding/index.md).

Report a bug with `lgs report`, which builds a redacted diagnostics bundle to
attach to the issue.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
