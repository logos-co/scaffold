# AGENTS.md

Context for AI coding agents working in this repository.

## What this repo is

`logos-scaffold` is a Rust CLI that builds, runs, and deploys Logos programs
against a local execution zone. It ships two binaries from one crate:
`logos-scaffold` and the alias `lgs`. They are functionally identical.

The crate also exposes a typed Rust API under `logos_scaffold::api`, so the CLI
and the library are two front ends over the same code. A change to command
behaviour usually needs a matching change to the API surface.

## Driving the CLI

If your task is to *use* scaffold rather than change it, read the skills in
`skills/` instead of this file. They are the maintained instructions:

| Skill | Use it for |
|---|---|
| `skills/lgs-cli` | Entry point. Driving the CLI, diagnosing errors, adopting scaffold in an existing project. |
| `skills/lez-template` | Working inside a default-template project. |
| `skills/spel-template` | Working inside a `--template spel` (SPEL framework) project. |
| `skills/basecamp` | Any `lgs basecamp` subcommand, or a project that builds `.lgx` modules. |

`skills/lgs-cli` routes into the other three once it knows the project type.

## Layout

| Path | Contents |
|---|---|
| `src/commands/` | One module per CLI command. Start here for behaviour changes. |
| `src/api/` | Public Rust API. Keep in sync with command behaviour. |
| `src/cli.rs` | clap definitions. The source of truth for flags. |
| `templates/` | The `default` (bare LEZ) project template. The `spel` template lives in the spel repo; `lgs new --template spel` shells out to `spel init`. |
| `skills/` | Agent skills, shipped into scaffolded projects. |
| `tests/` | Integration tests driven through `assert_cmd`. `tests/e2e/` is the end-to-end suite: the dogfooding scenarios against a real sequencer. |
| `docs/` | User documentation. |

## Before you change anything

Read `CONTRIBUTING.md` first. This project has an explicit triage bar: changes
should trace to a real project hitting real friction, or to demonstrated user
demand. Speculative refactors are likely to be closed.

## Checks

CI runs these on every PR:

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo +1.85 check --locked   # the `rust-version` in Cargo.toml
```

`.github/workflows/ci.yml` is authoritative. Run them before opening a PR.
Changes to templates, pins, or the `new`/`setup`/`build`/`doctor` paths also
trigger the heavier `template-e2e.yml` and `guest-reproducibility.yml`, and
merges to master that touch `src/`, `templates/`, `tests/e2e/` or `Cargo.lock`
run `dogfood-e2e.yml` (the whole scenario suite, about an hour); see their
`paths:` filters.

## Documentation rules

- `src/cli.rs` and `--help` are the source of truth for flags. `docs/commands.md`
  documents them and must be updated in the same change.
- `README.md` is the front door. Keep it short and keep install and first-run
  above the fold. Reference material belongs in `docs/`.
- `.dogfooding/` is the dogfooding specification: `product.md` holds the
  environment setup and the rules for a run, and `features/` holds the scenarios
  (IDs, priority, dependencies, exact steps, success criteria). Update it in the
  same PR whenever first-class commands, templates, or supported workflows
  change. See "Dogfooding context" below.
- `ADR.md` records architecture decisions and `FURPS.md` records requirements.
  Add to them rather than rewriting history.

## Constraints worth knowing

- The CLI is Unix-only. Localnet and process detection shell out to `lsof`,
  `ps`, and `kill`.
- Dependencies (LEZ, spel, basecamp, lgpm) are pinned by commit in
  `scaffold.toml` and resolved under a cache root at runtime. Do not hardcode
  checkout paths.
- Scaffold supports exactly one release stack, pinned in `src/constants.rs`
  (ADR "Scaffold Supports One Release Stack"). Do not add compatibility code
  for older LEZ, spel or basecamp releases. Everything scaffold knows about the
  pinned LEZ (paths, build args, the sequencer home, the wallet config, the dev
  funder) lives in `src/lez.rs`. Moving to a new stack means bumping the pins,
  bumping `SCAFFOLD_TOML_SCHEMA_VERSION`, and teaching `src/migrate.rs` the
  previous schema.
- Project-local binaries are never installed to PATH. Reach them through
  `lgs wallet -- …` and `lgs spel -- …`.
- Commands that produce machine-readable output take `--json`. Adding output to
  a command means considering both paths.

## Dogfooding context

`.dogfooding/` specifies the product behavior to check when dogfooding this repo. Its format
is described in `.dogfooding/index.md`. When you change product behavior (a feature, CLI, API,
UI flow, or the docs describing them), check whether the affected scenarios in
`.dogfooding/features/` still hold. Propose the edits to the user (add, change, or retire, per
scenario ID), and change the files only after they agree. Use the `update-dogfooding` skill
if you have it. After a full reconciliation, move `commit:` in `.dogfooding/index.md` to the
commit reviewed.

"What to rerun after a change" in `.dogfooding/index.md` maps a change area to the scenarios
to rerun.

`tests/e2e/` is the same scenarios as a program (`LGS_E2E=1 cargo test --release --test e2e`,
see `tests/e2e/README.md`). When you change, add or retire a scenario, change its function in
`tests/e2e/scenarios/` and its entry in `tests/e2e/registry.rs` in the same change: `cargo
test` fails when the two sides name different scenarios.
