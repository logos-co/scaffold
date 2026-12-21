# Changelog

Notable changes to `logos-scaffold`. Releases are published to crates.io by
the `publish-crate` workflow when a `vX.Y.Z` tag is pushed. The full commit
list for each release is on its
[GitHub release page](https://github.com/logos-co/scaffold/releases).

## 0.6.0

Scaffold 0.6.0 moves to the current Logos release stack and drops support for
everything older.

| Component | Release |
|---|---|
| LEZ | `v0.4.1` (on Logos Blockchain 0.4) |
| SPEL | `v0.8.1` (vendors LEZ `v0.4.1`) |
| Basecamp | `0.4.2`, with the `lgpm` it locks |
| risc0 `r0vm` / `cargo-risczero` | `3.1.0` |

### Upgrading a project

`scaffold.toml` moves to schema `0.3.0`. A project made by scaffold 0.5.x
fails every command with an error pointing at `init`, which migrates it in
place:

```bash
cd my-existing-project
lgs init    # re-pins LEZ, spel and basecamp; writes scaffold.toml.bak
lgs setup   # builds the new pins
```

`init` does not touch your program code. A project whose `Cargo.toml` still
depends on LEZ `v0.2.4` has to be moved to LEZ `v0.4.1` by hand; `lgs doctor`
reports it in the `project code targets the LEZ pin` row. Projects older than
0.5.x go through 0.5.0's `init` first
(`cargo install logos-scaffold --version 0.5.0`).

### Breaking changes

- Only the stack above is supported (#349). Pins on forks are left alone,
  with a hint.
- Removed: circuits management (`[circuits]`), `--prebuilt`, `build client`,
  the `lez-framework` template and `[framework.idl]`, deploy pacing, and the
  NSSA environment variable names.
- The localnet is LEZ's standalone sequencer, with its home in
  `.scaffold/localnet/home` and RPC on loopback. `localnet reset` also forgets
  recorded deployments.
- `deploy` runs the pinned `spel deploy` and records the deployed addresses in
  `.scaffold/state/deployments.json`. Program ids are those addresses.
- The default template is LEZ's `examples/program_deployment`.
- Test nodes read LEZ 0.4.1 blocks; state snapshots use
  `lgs-state-snapshot/2`.

### Features and fixes

- Tab completion installs itself: an interactive `lgs` run sets it up for
  bash, zsh or fish wherever the shell already loads completions from;
  `lgs completions install` covers shells that need an rc line (#350). Set
  `LOGOS_SCAFFOLD_NO_AUTO_COMPLETIONS=1` to opt out.
- `lgs` is the name everywhere: `--help`, every hint and next step, and the
  docs use the short name (#351).
- `[localnet].port` is honoured (#349).
- `localnet start` waits for a sequencer that is replaying its chain instead
  of killing it (#349).
- The wallet is non-interactive; `setup` imports the localnet's dev funder,
  and `wallet topup` also funds private accounts (#349).
- `run` passes `SCAFFOLD_PROGRAMS` and `SCAFFOLD_PROGRAM_ID_<name>` to hooks
  and prints the deployed program ids (#349).
- Deploys no longer wait ~60 s each on LEZ's default wallet polling
  (#349).
- `lgs … 2>&1 | head` ends quietly instead of exiting 101 (#349).
- basecamp: a relative `WAYLAND_DISPLAY` stays reachable under the private
  runtime dir (#346).
