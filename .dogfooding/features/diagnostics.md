---
feature: diagnostics
prefix: DIAG
surface: cli
scenarios:
  - id: DIAG-001
    title: doctor gives actionable checks, also as JSON
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 D2
    depends_on: [BUILD-001]
  - id: DIAG-004
    title: report produces a support bundle without wallet secrets
    priority: P1
    provenance: documented
    source: DOGFOODING.md@740e5e9 D5
    depends_on: [BUILD-001]
  - id: DIAG-005
    title: Tab completion works without setup
    priority: P2
    provenance: documented
    source: docs/commands.md
  - id: DIAG-006
    title: doctor checks the wallet's sequencer address
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 D2
    depends_on: [BUILD-001]
retired: [DIAG-002, DIAG-003]
---

# Diagnostics

`doctor` checks the project: toolchain, pins, spel/LEZ alignment, guest build mode, wallet
and localnet. It prints next steps, with `--json` for CI. `report` collects an
allowlisted, redacted `.tar.gz` for bug reports. `completions` prints shell completion
scripts. Related: [Setup and build](setup-and-build.md), [Localnet](localnet.md),
[Basecamp setup](basecamp-setup.md) (`basecamp doctor`).

`10.255.255.1` stands for an address that never answers. Before any step that uses it, check
that `curl -m 3 http://10.255.255.1:3040` times out (exit 28). A sandbox that refuses it at
once makes the timing checks pass for the wrong reason: note that in the report.

## DIAG-001 — doctor gives actionable checks, also as JSON

### Expected
`doctor` prints `PASS`/`WARN`/`FAIL` rows and next steps for anything not passing, and exits
non-zero on any FAIL. It covers the LEZ and spel pins against the release stack (`lez pin
matches scaffold default`, `spel pin matches scaffold default (v0.8.1)`), whether the pinned
spel vendors the same LEZ (`spel vendors matching LEZ`), whether the project's own Cargo
manifests depend on the pinned LEZ (`project code targets the LEZ pin`: a WARN naming each
dependency on another revision, as after migrating an old project), and a `guest build` row naming the mode and the risc0 builder tag. In docker
mode that row is a FAIL when `cargo-risczero`, `docker` or the daemon is missing, and the
`container runtime` row is a WARN; with `[build].guest = "local"` both pass (BUILD-005). The
`docker info` probe is bounded: a runtime that does not answer costs one 10s timeout, and
both rows say it `did not answer within 10s`. When `DOCKER_HOST` (or `CONTAINER_HOST` for
podman) is set, the remediation names that variable, never its value. `--json` is pure JSON
with at least `status`, `summary`, `checks` and `next_steps`.

### Preconditions
BUILD-001. Back up `scaffold.toml`. Step 4 needs a project without `[build].guest`.

### Steps
1. `"$SCAFFOLD_BIN" doctor; "$SCAFFOLD_BIN" doctor --json | jq -e '.status and .summary and .checks and .next_steps'`
2. Set `[repos.spel].pin` to spel v0.7.0's commit, run `"$SCAFFOLD_BIN" doctor | grep spel; echo "exit=$?"`, restore.
3. Add a `[circuits]` table with `version = "0.4.2"`, run `"$SCAFFOLD_BIN" doctor; echo "exit=$?"`, restore.
4. `time DOCKER_HOST=tcp://10.255.255.1:2375 "$SCAFFOLD_BIN" doctor | grep -A1 -E 'container runtime|guest build'`

### Success criteria
- Step 1: every non-PASS row has an actionable next step, the `guest build` row names its
  mode (and `risczero/risc0-guest-builder:<tag>` in docker mode), and `jq -e` exits 0.
- Step 2: `spel pin matches scaffold default` is a WARN naming both pins, with a remediation
  that restores the default pin; `repo spel` and `spel binary` FAIL with `Run \`logos-scaffold
  setup\``, and `spel vendors matching LEZ` says it is skipped until spel is cloned (after a
  `setup` it would report that v0.7.0 vendors LEZ v0.2.x). Step 3 is unchanged from step 1 (26 PASS on a ready
  project): schema 0.3.0 has no circuits setting, and a leftover table is ignored like any
  unknown one (`init` removes it when migrating).
- Step 4 finishes in well under 30s. `container runtime` is WARN and `guest build` is FAIL,
  both with `` `docker info` did not answer within 10s``. Both remediations name
  `DOCKER_HOST` and neither prints `10.255.255.1`.

## DIAG-004 — report produces a support bundle without wallet secrets

### Expected
`report` prints a completion message, the archive path and a warning to inspect it before
sharing. The default location is `.scaffold/reports/*.tar.gz`; `--out PATH` and `--tail N`
are honoured. The archive contains `README.txt`, `manifest.json`, `diagnostics/doctor.json`,
`diagnostics/localnet-status.json` and `summaries/build-evidence.json`. No file from
`.scaffold/wallet/` is in it, and absolute local paths are scrubbed. `report` embeds doctor's
output, so it inherits the bounded runtime probe.

### Preconditions
BUILD-001, ideally after a localnet start or a build.

### Steps
1. `"$SCAFFOLD_BIN" report --tail 200; ls .scaffold/reports/`
2. `A="$PWD/artifacts/support-report.tar.gz"; "$SCAFFOLD_BIN" report --out "$A" && tar -tzf "$A" | sort`
3. `tar -tzf "$A" | grep -i wallet; tar -xzf "$A" -O | grep -c "$HOME"`
4. `time DOCKER_HOST=tcp://10.255.255.1:2375 "$SCAFFOLD_BIN" report --out /tmp/r.tar.gz`

### Success criteria
- Both archives exist, the inspect warning is printed, and every file listed above is in the
  archive.
- Step 3 shows no `.scaffold/wallet` content and prints `0` (record any hit).
- Step 4 completes in well under 30s.

### Notes
Never upload an archive without listing its contents and asking the user.

## DIAG-005 — Tab completion works without setup

### Expected
An interactive run of `lgs` (stdin and stderr are terminals, `CI` unset), even just `lgs
--help`, installs completions for the shell in `$SHELL` where that shell already loads them
from, and only under `$HOME`: bash
`${BASH_COMPLETION_USER_DIR:-~/.local/share/bash-completion}/completions/{lgs,logos-scaffold}`,
fish `~/.config/fish/completions/{lgs,logos-scaffold}.fish`, zsh `_lgs` in oh-my-zsh's
`completions/` or a writable `fpath` directory under `$HOME`. It prints one line naming the
file (nothing under `-q` / `LOGOS_SCAFFOLD_QUIET=1`, but it still installs); later runs are
silent and spawn no `zsh`. Scripts carry a `# logos-scaffold completions <version>` stamp
(line 2; zsh's line 1 is `#compdef lgs logos-scaffold`), and an older stamp is refreshed.
Without such a directory, even as root where system `fpath` directories are writable, it
writes nothing outside `$HOME` and prints a one-time hint to run `lgs completions install`,
which uses a writable shared `fpath` directory if there is one, else writes `~/.zfunc/_lgs`
and one marked block in `~/.zshrc`; a second `install` changes nothing.
`LOGOS_SCAFFOLD_NO_AUTO_COMPLETIONS=1`, a non-interactive run, or `CI=1` writes nothing.
`completions <bash|zsh|fish>` prints the script.

### Preconditions
bash with the bash-completion package; zsh and fish to cover those. A throwaway `HOME`
(`H=$(mktemp -d)`), and `script` (util-linux) to give the command a terminal. For the zsh
hint, a user who cannot write any default `fpath` directory (a normal user on Linux).

### Steps
1. `for i in 1 2; do script -qec "env -u CI HOME=$H SHELL=/bin/bash $SCAFFOLD_BIN --version" /dev/null; done; ls $H/.local/share/bash-completion/completions; sed -n 2p $H/.local/share/bash-completion/completions/lgs`
2. In a new interactive bash with `HOME=$H` and bash-completion loaded, type `lgs localnet st`
   and press Tab, then `logos-scaffold wal` and Tab.
3. As the normal user with `SHELL=/usr/bin/zsh`: run `script -qec "$SCAFFOLD_BIN --version"
   /dev/null` twice, then `"$SCAFFOLD_BIN" completions install` twice, `tail -4 ~/.zshrc`, and
   in a new zsh type `lgs loc` and press Tab.
4. Fish: as step 1 with `SHELL=/usr/bin/fish`, then
   `fish -c 'complete -C "lgs loc"; complete -C "logos-scaffold localnet st"'`.
5. `H2=$(mktemp -d); script -qec "env HOME=$H2 SHELL=/bin/bash LOGOS_SCAFFOLD_NO_AUTO_COMPLETIONS=1 $SCAFFOLD_BIN --version" /dev/null; env HOME=$H2 SHELL=/bin/bash $SCAFFOLD_BIN --version; ls -A $H2`
6. `H3=$(mktemp -d); script -qec "env -u CI HOME=$H3 SHELL=/bin/bash $SCAFFOLD_BIN -q --version" /dev/null; ls $H3/.local/share/bash-completion/completions`
7. As root with `SHELL=/usr/bin/zsh` and no oh-my-zsh: `ls -A /usr/local/share/zsh/site-functions > /tmp/before; script -qec "env -u CI HOME=$(mktemp -d) $SCAFFOLD_BIN --version" /dev/null; ls -A /usr/local/share/zsh/site-functions | diff /tmp/before -`

### Success criteria
- Step 1: the first run prints `lgs: enabled Tab completion for bash (…)`, the second nothing
  extra; both files exist and line 2 is the version stamp.
- Step 2 offers `start status stop` and completes `wallet`.
- Step 3: the first run prints the `lgs completions install` hint, the second nothing; the
  first `install` reports `~/.zfunc/_lgs` and `(loaded from ~/.zshrc)`, the second `already
  installed`, and `.zshrc` holds exactly one `# >>> logos-scaffold completions >>>` block;
  Tab completes `localnet`.
- Step 4: the first run reports the fish file; both `complete -C` calls list subcommands.
- Step 5 lists nothing: opted-out and non-interactive runs write nothing.
- Step 6 prints only the version line, and both bash files exist.
- Step 7 prints the one-time hint and the `diff` is empty: nothing was written (or probed)
  outside `$HOME`.

### Notes
`$SHELL` is the login shell, not necessarily the one being typed in; `completions install
--shell <s>` targets another. A completion file scaffold did not write (no stamp) is never
overwritten: `install` fails naming it.

## DIAG-006 — doctor checks the wallet's sequencer address

### Expected
The `wallet network config` row passes when the address the wallet will use is a loopback
host (`127.0.0.1`, `localhost` or `::1`) on exactly `[localnet].port`. Otherwise it warns,
and the detail names the address it found, or says `wallet config names no sequencer
address`. The remediation names the key the LEZ v0.4 wallet reads,
`sequencer.sequencer_addr`. A top-level `sequencer_addr` does not change the verdict,
because the wallet never reads it. A missing config warns with `Run
\`logos-scaffold setup\``; an unparseable one warns that it could not be parsed, with the
remediation to fix the JSON by hand or delete the file and run `setup` (`setup` never
overwrites an existing config). `doctor` probes the wallet's target (bounded, like `deploy`)
before calling `wallet check-health`, which has no timeout of its own, so an address that
never answers costs seconds, not minutes.

### Preconditions
BUILD-001 and localnet running. `C=.scaffold/wallet/wallet_config.json`. Run each mutation as
its own command and restore `$C` from a backup after each one, also when a step is
interrupted (`cp $C /tmp/wc.bak; trap 'cp /tmp/wc.bak $C' EXIT`); a hanging step inside a
scripted loop otherwise lets the next step run on the wrong config.
`row() { "$SCAFFOLD_BIN" doctor | grep -A1 -E 'wallet network config|wallet usability'; }`

### Steps
1. `row`
2. `jq '.sequencer.sequencer_addr="http://10.255.255.1:3040"' /tmp/wc.bak > $C; time row`
3. `jq '.sequencer.sequencer_addr="http://10.255.255.1:3040" | .sequencer_addr="http://127.0.0.1:3040"' /tmp/wc.bak > $C; row`
4. `jq '.sequencer.sequencer_addr="http://127.0.0.1:30400"' /tmp/wc.bak > $C; row`
5. `echo '{"sequencer_addr": "http://127.0.0.1:3040"}' > $C; row`
6. `echo '{ "sequencer": { ' > $C; row`, then restore `$C`.

### Success criteria
- Step 1 is PASS on a fresh setup.
- Step 2 finishes in a few seconds. `wallet network config` is WARN naming
  `http://10.255.255.1:3040`, with the remediation `Set sequencer.sequencer_addr in
  .scaffold/wallet/wallet_config.json to http://127.0.0.1:<port>`; `wallet usability` is WARN
  with `wallet cannot reach its configured sequencer at http://10.255.255.1:3040`.
- Step 3 is the same WARN (a PASS is the regression). Step 4 is WARN: no prefix match on the
  port.
- Step 5 is WARN with `wallet config names no sequencer address` (the top-level key is not
  the wallet's).
- Step 6 is WARN, `could not parse`, with the fix-or-delete remediation.
