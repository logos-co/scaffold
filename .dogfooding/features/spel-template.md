---
feature: spel-template
prefix: SPEL
surface: cli
scenarios:
  - id: SPEL-001
    title: Create a spel project with pinned versions
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 L1
  - id: SPEL-002
    title: Set up and build a spel project
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 L1
    depends_on: [SPEL-001]
  - id: SPEL-003
    title: Regenerate the IDL
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 L2
    depends_on: [SPEL-001]
  - id: SPEL-005
    title: Deploy, send messages and inspect state through spel
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 L4
    depends_on: [SPEL-002]
retired: [SPEL-004, SPEL-006]
---

# spel template

`new --template spel` (the README quick start) delegates generation to `spel init` from a
spel CLI that scaffold clones and builds at `DEFAULT_SPEL` (v0.8.1, on LEZ v0.4.1) in the
cache. No global `spel` is needed. A spel 0.8 project is an actor program: a core crate with
the message enum and state type, a handler crate, and a risc0 guest. It builds its guest
through its own `Makefile` (`make build` = `cargo risczero build` in Docker) and generates
its IDL with `make idl`. `lgs spel -- …` runs the vendored binary against the project wallet.
Related: [Project creation](project-creation.md) (CREATE-004 covers `--vendor-deps`),
[Run pipeline](run-pipeline.md), [Deploy](deploy.md).

The spel guest has no local build mode. On a host without Docker, SPEL-001 and SPEL-003 run
locally; run SPEL-002 and SPEL-005 on a Docker-capable host (a GitHub-hosted runner works),
or cite the `template-e2e.yml` run for SPEL-002's build and report SPEL-005 as skipped.

## SPEL-001 — Create a spel project with pinned versions

### Expected
`new <name> --template spel` prints `Pinned LEZ: v0.4.1  (<sha>)` and `Pinned spel: v0.8.1
(<sha>)`. It creates `spel.toml`, a `Makefile`, `<name>_core/`, `<name>_program/`,
`guest/src/bin/<name>.rs` and `scaffold.toml` with `[framework] kind = "spel"`. The guest's
`lee_core` dependency is LEZ at `tag = "v0.4.1"`, never a branch. Any `spel` on `PATH` is
irrelevant.

### Preconditions
None (the spel CLI is built during this step, minutes on a cold cache). On Linux, the PCSC
headers are installed.

### Steps
1. `cd "$SCRATCH_ROOT" && "$SCAFFOLD_BIN" new dogfood-spel --template spel`
2. `cd dogfood-spel && ls -d spel.toml Makefile dogfood_spel_core dogfood_spel_program guest/src/bin; grep -n 'lee_core\|spel' guest/Cargo.toml; grep -A1 '^\[framework\]' scaffold.toml`

### Success criteria
- Exit 0, the pins are printed, and no `Directory '<name>' already exists` error appears.
- All listed paths exist, `lee_core` uses `tag = "v0.4.1"`, and the framework kind is `spel`.

## SPEL-002 — Set up and build a spel project

### Expected
`setup`, `localnet start` and `doctor` behave as they do for the default template, and
`doctor` reports zero FAIL. `build` runs `make build SPEL=<vendored spel>` (the Docker guest
build, whatever `[build].guest` says) and then `make idl`, leaving `<name>-idl.json` at the
project root and the guest at the `binary` path `spel.toml` names. `build --guest local`
prints `Note: --guest local does not apply to spel projects` and still builds in Docker.

### Preconditions
SPEL-001, Docker, `cargo-risczero` 3.1.0, and the risc0 C++ toolchain.

### Steps
1. `"$SCAFFOLD_BIN" setup && "$SCAFFOLD_BIN" localnet start && "$SCAFFOLD_BIN" doctor`
2. `"$SCAFFOLD_BIN" build && ls ./*-idl.json guest/target/riscv32im-risc0-zkvm-elf/docker/`
3. `P=$PWD; ( cd / && "$SCAFFOLD_BIN" build --guest local "$P" )`

### Success criteria
- `doctor` shows 0 FAIL, `build` exits 0, and the IDL plus the docker `.bin` exist.
- Step 3 prints the `--guest local` note, runs `make build` (Docker) and exits 0; the
  positional project path makes it work from `/`.

### Notes
The first build takes 5–15 minutes.

## SPEL-003 — Regenerate the IDL

### Expected
`build idl` prints ``Generating IDL via `make idl` (spel project)...``, runs `make idl` with
`SPEL` set to the vendored spel in the scaffold cache (make's echoed recipe shows that path,
not a `spel` on `PATH`), and the Makefile prints `✅ <name>-idl.json`. The file is valid JSON
(IDL version 2: `messages`, `state_types`, …). No `idl/` directory is created, and no IDL
JSON is printed to the terminal in place of the file. It takes `[project-path]` and works
from outside the project. `--guest` is rejected with `build idl`. In a default-template
project `build idl` fails with ``\`build idl\` only applies to \`spel\` projects``.

### Preconditions
SPEL-001. No Docker needed. `spel generate-idl` reads the core crate's `#[message]`/`#[state]`
markers from source and compiles nothing, so it takes about a second.

### Steps
1. `"$SCAFFOLD_BIN" build idl | tee /tmp/idl.out; jq -e '.messages' ./*-idl.json > /dev/null; ls -d idl; grep -c '^{' /tmp/idl.out`
2. `P=$PWD; rm ./*-idl.json; ( cd / && "$SCAFFOLD_BIN" build idl "$P" ); ls "$P"/*-idl.json`
3. `"$SCAFFOLD_BIN" build --guest docker idl; echo "exit=$?"`
4. `( cd "$SCRATCH_ROOT/dogfood-default" && "$SCAFFOLD_BIN" build idl; echo "exit=$?" )`

### Success criteria
- Step 1: the `Generating IDL via` and `✅` lines appear, the echoed `generate-idl` command
  is the cache's spel, the file parses with a `messages` key, `ls -d idl` fails and the
  `grep -c` prints `0`.
- Step 2 recreates the IDL from `/`.
- Step 3 exits non-zero with `` `--guest` applies to `logos-scaffold build` ``.
- Step 4 exits non-zero with the `only applies to \`spel\` projects` error, naming
  `framework.kind = \`default\``.

## SPEL-005 — Deploy, send messages and inspect state through spel

### Expected
`deploy` runs `spel deploy --fee-payer <default account>`, prints the program's address as
`program_id`, and spel records it in `spel.toml`. `lgs spel -- send --root alice --signer
alice -- increment --by 2` (alice a public account in the project wallet, paid by the
project default via `--fee-payer`) exits 0 and prints the fee charged, and `lgs spel --
inspect alice@<name>` shows `{"count": "2"}`. `lgs spel --` always uses the project wallet,
whatever the shell exports. With localnet down, the `wallet --` and `spel --` passthroughs
forward the tool's own error without a scaffold hint, and `wallet --` ends with `error:
wallet passthrough command failed`; only `deploy` and `topup` add the sequencer-unavailable
hint (DEPLOY-006, WALLET-004).

### Preconditions
SPEL-002 with localnet running, and the project's default account funded
(`"$SCAFFOLD_BIN" wallet topup`): deploys are paid by it (see [Deploy](deploy.md)).

### Steps
1. `"$SCAFFOLD_BIN" deploy; grep address spel.toml`
2. `"$SCAFFOLD_BIN" wallet -- account new public --label alice`
3. `PAYER=$(sed -n 's|^default_address=||p' .scaffold/state/wallet.state); "$SCAFFOLD_BIN" spel -- send --root alice --signer alice --fee-payer "$PAYER" -- increment --by 2; echo "exit=$?"`
4. `"$SCAFFOLD_BIN" spel -- inspect alice@dogfood_spel`
5. `LEE_WALLET_HOME_DIR=/tmp/elsewhere "$SCAFFOLD_BIN" spel -- inspect alice@dogfood_spel`
6. `"$SCAFFOLD_BIN" localnet stop; "$SCAFFOLD_BIN" wallet -- check-health; echo "exit=$?"; "$SCAFFOLD_BIN" spel -- inspect alice@dogfood_spel; echo "exit=$?"; "$SCAFFOLD_BIN" localnet start`

### Success criteria
- Step 1 prints `program_id:`, and `spel.toml` has the same `address`.
- Step 3 exits 0 and prints the fee. Steps 4 and 5 both show `count` 2.
- Step 6: both commands exit non-zero with the tool's own error and no scaffold hint.

### Notes
`send` exits `2` when nothing changed (refused in simulation, reverted, or a no-op): a `2`
here means the message did not apply. Message variants are Borsh-positional, so CLI message
names are the kebab-case variant names from the IDL.
