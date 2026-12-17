pub(crate) const EXAMPLES_ROOT: &str = r"Examples:
  lgs create my-app
  lgs init
  lgs setup
  lgs build
  lgs deploy --json
  lgs localnet start
  lgs localnet status --json
  lgs doctor --json

Environment:
  LOGOS_SCAFFOLD_QUIET   If set to 1, true, yes, or on, suppresses echoed external commands (same as --quiet).
  LOGOS_SCAFFOLD_WALLET_PASSWORD   Optional password for wallet subprocess stdin (see wallet and deploy help).";

pub(crate) const EXAMPLES_CREATE: &str = r"Examples:
  lgs create my-app
  lgs new my-app --template default
  lgs create my-app --vendor-deps --lez-path /abs/path/to/lez
  lgs create my-app --cache-root ~/.cache/logos-scaffold";

pub(crate) const EXAMPLES_INIT: &str = r"Examples:
  lgs init
  lgs init --dry-run
  lgs init --no-backup
  cd my-project && lgs init

Migration safety:
  When scaffold.toml exists at an older schema, `init` rewrites it in place.
  By default a sibling scaffold.toml.bak is written first; pass --no-backup
  to skip. Use --dry-run to preview the change without touching disk.";

pub(crate) const EXAMPLES_SETUP: &str = r"Examples:
  lgs setup

Run inside a project directory that contains scaffold.toml (after create or init).";

pub(crate) const EXAMPLES_BUILD: &str = r"Examples:
  lgs build
  lgs build ./my-project
  lgs build idl
  lgs build idl ./my-project
  lgs build --guest local

Guest build strategy:
  Guest programs build inside the pinned risczero/risc0-guest-builder
  container by default, for a reproducible program_id (needs Docker and
  cargo-risczero). --guest local builds them with the host risc0 toolchain
  instead: faster and Docker-free, but program_id can differ across machines.
  Set [build].guest in scaffold.toml to make the choice permanent.";

pub(crate) const EXAMPLES_DEPLOY: &str = r"Examples:
  lgs deploy
  lgs deploy hello_world
  lgs deploy --program-path /path/to/program.bin
  lgs deploy --json
  lgs deploy hello_world --json

Machine-readable output:
  Use --json for stable parsing (recommended for automation).

Environment:
  LOGOS_SCAFFOLD_WALLET_PASSWORD   Password sent to the wallet binary on stdin; do not log this value.";

pub(crate) const EXAMPLES_LOCALNET_START: &str = r"Examples:
  lgs localnet start
  lgs localnet start --timeout-sec 45";

pub(crate) const EXAMPLES_LOCALNET_STOP: &str = r"Examples:
  lgs localnet stop";

pub(crate) const EXAMPLES_LOCALNET_STATUS: &str = r"Examples:
  lgs localnet status
  lgs localnet status --json";

pub(crate) const EXAMPLES_LOCALNET_LOGS: &str = r"Examples:
  lgs localnet logs
  lgs localnet logs --tail 500
  lgs localnet logs --tail 50 --json";

pub(crate) const EXAMPLES_LOCALNET_RESET: &str = r"Examples:
  lgs localnet reset --dry-run
  lgs localnet reset --yes
  lgs localnet reset --reset-wallet --yes
  lgs localnet reset --reset-wallet --dry-run --verify-timeout-sec 60

Safety:
  Destructive (wipes sequencer DB; --reset-wallet also deletes keypairs irrecoverably).
  --yes is required unless --dry-run is passed.";

pub(crate) const EXAMPLES_WALLET: &str = r"Examples:
  lgs wallet list
  lgs wallet topup --dry-run
  lgs wallet -- account list
  lgs wallet -- --help

Environment:
  LOGOS_SCAFFOLD_WALLET_PASSWORD   Optional; local dev default if unset.";

pub(crate) const EXAMPLES_WALLET_LIST: &str = r"Examples:
  lgs wallet list
  lgs wallet list --long
  lgs wallet list --json

Passthrough (inner wallet CLI):
  lgs wallet -- --help
  lgs wallet -- account list

Environment:
  LOGOS_SCAFFOLD_WALLET_PASSWORD   Optional; local dev default if unset.";

pub(crate) const EXAMPLES_WALLET_TOPUP: &str = r"Examples:
  lgs wallet topup
  lgs wallet topup Public/6iArKUXxhUJqS7kCaPNhwMWt3ro71PDyBj7jwAyE2VQV
  lgs wallet topup --address Public/6iArKUXxhUJqS7kCaPNhwMWt3ro71PDyBj7jwAyE2VQV
  lgs wallet topup --dry-run
  lgs wallet topup --json

Exit codes:
  0  topup confirmed.
  non-zero  any other outcome, including `submitted but confirmation timed out`
            (status: pending — the topup may still land; retry or check balance).

Environment:
  LOGOS_SCAFFOLD_WALLET_PASSWORD   Optional; local dev default if unset.";

pub(crate) const EXAMPLES_WALLET_DEFAULT_SET: &str = r"Examples:
  lgs wallet default set Public/6iArKUXxhUJqS7kCaPNhwMWt3ro71PDyBj7jwAyE2VQV
  lgs wallet default set --address Public/6iArKUXxhUJqS7kCaPNhwMWt3ro71PDyBj7jwAyE2VQV

Environment:
  LOGOS_SCAFFOLD_WALLET_PASSWORD   Optional; local dev default if unset.";

pub(crate) const EXAMPLES_DOCTOR: &str = r"Examples:
  lgs doctor
  lgs doctor --json";

pub(crate) const EXAMPLES_TUI: &str = r"Run it from inside a project. Every key runs the matching `lgs` command
(r = `lgs run`, b = `lgs build`, d = `lgs deploy <selected>`, ...) and shows
its output; the bottom line lists the keys.

Examples:
  lgs tui";

pub(crate) const EXAMPLES_REPORT: &str = r"Examples:
  lgs report
  lgs report --out /tmp/diag.tar.gz
  lgs report --tail 1000";

pub(crate) const EXAMPLES_COMPLETIONS: &str = r"Examples:
  lgs completions install
  lgs completions install --shell zsh --dry-run
  lgs completions fish > ~/.config/fish/completions/lgs.fish";

pub(crate) const EXAMPLES_COMPLETIONS_INSTALL: &str = r"Examples:
  lgs completions install
  lgs completions install --shell bash
  lgs completions install --dry-run";
