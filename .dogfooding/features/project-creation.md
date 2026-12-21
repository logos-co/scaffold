---
feature: project-creation
prefix: CREATE
surface: cli
scenarios:
  - id: CREATE-001
    title: Create a default-template project
    priority: P0
    provenance: documented
    source: DOGFOODING.md@740e5e9 D1
  - id: CREATE-003
    title: Template selection and the create alias
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 E2
    depends_on: [CREATE-001]
  - id: CREATE-004
    title: Vendor dependencies into the project
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 E2
  - id: CREATE-005
    title: Cache checkouts are isolated by cache root, pin and LEZ source
    priority: P2
    provenance: documented
    source: DOGFOODING.md@740e5e9 E2
  - id: CREATE-007
    title: Adopt an existing directory with init
    priority: P1
    provenance: documented
    source: docs/commands.md
  - id: CREATE-008
    title: Migrate an old scaffold.toml with init
    priority: P1
    provenance: documented
    source: ADR.md
    depends_on: [CREATE-001]
retired: [CREATE-002, CREATE-006]
---

# Project creation

Developers get a runnable project in one command (`new`/`create`), or adopt scaffold in an
existing directory with `init`. `init` is also the single migration entry point for older
`scaffold.toml` schemas. Related: [Setup and build](setup-and-build.md),
[spel template](spel-template.md), [AI skills](ai-skills.md).

## CREATE-001 — Create a default-template project

### Expected
`new <name>` creates `<name>/` from the `default` template and prints the destination path,
the pinned LEZ commit and the cache root. The generated `scaffold.toml` is schema `0.3.0`
with `[repos.lez]` (LEZ v0.4.1's commit) and `[repos.spel]` (spel v0.8.1's) as source and
pin with no `path` key, `[repos.basecamp]` and `[repos.lgpm]` (basecamp 0.4.2's set),
`[wallet].home_dir`, `[framework] kind = "default"` and `[localnet]`. It has no `[circuits]`
table and no wallet binary field. The generated `Cargo.toml` is a standalone workspace that
takes LEZ's crates as git dependencies at the pinned commit and pins `risc0-zkvm` with an
exact `=3.1.0`, the version of the `r0vm` that scaffold provisions.

### Preconditions
Freshly built `$SCAFFOLD_BIN`, a writable `$SCRATCH_ROOT`, and network access: the first
`new` on a cache root clones LEZ into it (about a minute).

### Steps
1. `cd "$SCRATCH_ROOT" && "$SCAFFOLD_BIN" new dogfood-default`
2. `grep -n '^\[' dogfood-default/scaffold.toml; grep -n 'binary\|home_dir' dogfood-default/scaffold.toml`
3. `ls dogfood-default/src/bin; grep -n 'risc0\|rev = ' dogfood-default/Cargo.toml; cat dogfood-default/rust-toolchain.toml`

### Success criteria
- Exit 0, and the output names the path, LEZ pin and cache root.
- `scaffold.toml` says `version = "0.3.0"`, has `[wallet]` with `home_dir`, and has neither
  `[circuits]` nor a `binary =` line.
- `src/bin/` contains LEZ's seven `run_hello_world*.rs` runners, every LEZ git dependency
  carries the `[repos.lez].pin` revision, `risc0-zkvm` is `"=3.1.0"`, and the toolchain
  channel is `1.98.1` (LEZ v0.4.1's). `.cargo/config.toml` sets `HOST_CC`/`HOST_CXX` (the
  values `lgs build` uses, so `lgs` and plain `cargo` share one build cache).

## CREATE-003 — Template selection and the create alias

### Expected
`create <name>` behaves exactly like `new <name>`. An unknown `--template` (including the
retired `lez-framework`) fails with an error that lists `default` and `spel`; it never falls
back to `default` silently and creates nothing.

### Preconditions
CREATE-001.

### Steps
1. `cd "$SCRATCH_ROOT" && "$SCAFFOLD_BIN" create dogfood-create`, then
   `diff <(cd dogfood-default && find . -path ./.scaffold -prune -o -type f -print | sort) <(cd dogfood-create && find . -path ./.scaffold -prune -o -type f -print | sort)`
   (compare before anything is built in `dogfood-default`, or prune `target` too).
2. `"$SCAFFOLD_BIN" new dogfood-invalid --template nonexistent-template; echo "exit=$?"; ls -d dogfood-invalid`
3. `"$SCAFFOLD_BIN" new dogfood-lez-alias --template lez-framework; echo "exit=$?"; ls -d dogfood-lez-alias`

### Success criteria
- Step 1 exits 0 and the `diff` is empty.
- Step 2 exits non-zero, names `default` and `spel`, and creates no directory.
- Step 3 fails the same way as step 2 and creates no directory.

## CREATE-004 — Vendor dependencies into the project

### Expected
`--vendor-deps` clones the pinned dependency into the project and records its relative path
in `scaffold.toml`. For the default template that is LEZ at creation
(`.scaffold/repos/lez`, `[repos.lez].path`); spel is vendored there when `setup` first needs
it. For `--template spel` it is spel too (`.scaffold/repos/spel`, `[repos.spel].path`), and
the clone happens after `spel init` returns, so creation never fails with `Directory '<name>'
already exists`.

### Preconditions
For step 2, SPEL-001 has built the spel CLI (or allow minutes for it).

### Steps
1. `"$SCAFFOLD_BIN" new dogfood-vendor --vendor-deps`, then
   `git -C dogfood-vendor/.scaffold/repos/lez rev-parse HEAD; grep -A4 'repos.lez' dogfood-vendor/scaffold.toml`
2. `"$SCAFFOLD_BIN" new dogfood-spel-vendored --template spel --vendor-deps`, then
   `git -C dogfood-spel-vendored/.scaffold/repos/spel rev-parse HEAD; grep -A3 'repos.spel' dogfood-spel-vendored/scaffold.toml`

### Success criteria
- Each vendored HEAD equals the pin recorded in its `[repos.*]` table, and `path` is the
  relative `.scaffold/repos/<name>`.

## CREATE-005 — Cache checkouts are isolated by cache root, pin and LEZ source

### Expected
`--cache-root DIR` is honoured and written to `scaffold.toml`, and non-vendored LEZ lands in
`DIR/repos/lez/<pin>/`. Checkouts are never shared across pins or sources: a project with a
different `[repos.lez].pin` gets `DIR/repos/lez/<other-pin>/`, and a project created with
`--lez-path <checkout>` (legacy alias `--lssa-path`) gets `DIR/repos/lez/<pin>-src-<hash>/`,
which `test-node pins --json` reports with `checkout_ownership: managed_cache`. Existing
checkouts keep their HEAD and build output. A `--lez-path` that does not exist fails with an
error naming it.

### Preconditions
`LOGOS_SCAFFOLD_CACHE_ROOT` **unset** for every command here (`env -u
LOGOS_SCAFFOLD_CACHE_ROOT …`): the variable outranks `[scaffold].cache_root`, so with it
exported this scenario tests the wrong layer. An older LEZ commit SHA for step 2 (for
example an earlier release tag's commit), and `NOCARGO`, a `PATH` without `cargo` ("Rules
for a run" in [product.md](../product.md)). A local LEZ clone for step 3, for example
`git clone <cache>/repos/lez/<pin> /tmp/lez-src` (TNODE-006 uses the same clone).

### Steps
1. `"$SCAFFOLD_BIN" new dogfood-cache --cache-root "$SCRATCH_ROOT/custom-cache"`
2. `"$SCAFFOLD_BIN" new dogfood-cache2 --cache-root "$SCRATCH_ROOT/custom-cache"`, set
   `[repos.lez].pin` in `dogfood-cache2/scaffold.toml` to the older SHA, then
   `( cd dogfood-cache2 && env PATH="$NOCARGO" "$SCAFFOLD_BIN" setup )`. Only the clone matters:
   without `cargo` on `PATH`, `setup` checks the pin out and stops at its first build.
3. `"$SCAFFOLD_BIN" new dogfood-lezpath --cache-root "$SCRATCH_ROOT/custom-cache" --lez-path /tmp/lez-src`,
   then `"$SCAFFOLD_BIN" test-node pins --project dogfood-lezpath --json | jq '.lez_checkout, .checkout_ownership'`
4. `for d in "$SCRATCH_ROOT"/custom-cache/repos/lez/*/; do echo "$d $(git -C "$d" rev-parse HEAD)"; done`,
   then `( cd dogfood-cache2 && "$SCAFFOLD_BIN" doctor | grep 'cache root' )`
5. `"$SCAFFOLD_BIN" new dogfood-badpath --lez-path /does/not/exist; echo "exit=$?"`

### Success criteria
- `scaffold.toml` of each project has `cache_root = "<custom-cache>"`.
- Step 4 lists three directories: `<pin>`, `<older-sha>` and `<pin>-src-<hash>`, each at its
  own commit; the first one's HEAD did not move. `doctor` says `(from scaffold.toml
  [scaffold].cache_root)`.
- Step 3 reports the `<pin>-src-<hash>` directory with `managed_cache`.
- Step 5 exits non-zero and names `/does/not/exist`.

### Notes
Projects created by scaffold ≤ 0.4.0 with a non-default source rebuild once into
`<pin>-src-<hash>/` (about 10 minutes). That is expected.

## CREATE-007 — Adopt an existing directory with init

### Expected
In a directory with no `scaffold.toml`, `init` writes a schema-0.3.0 `scaffold.toml` with
defaults, creates `.scaffold/{state,logs}`, appends `.scaffold` to `.gitignore` and installs
the AI skills (`AGENTS.md`, `.claude/skills/`, `.cursor/rules/`). `--dry-run` previews
without writing.

### Preconditions
None.

### Steps
1. `mkdir "$SCRATCH_ROOT/adopt" && cd "$SCRATCH_ROOT/adopt" && "$SCAFFOLD_BIN" init --dry-run && ls -A`
2. `"$SCAFFOLD_BIN" init && ls -A . .scaffold && cat .gitignore`

### Success criteria
- After step 1 the directory is still empty.
- After step 2 it contains `scaffold.toml`, `.scaffold/state`, `.scaffold/logs`, `AGENTS.md`,
  `.claude` and `.cursor`, and `.gitignore` contains `.scaffold`.

## CREATE-008 — Migrate an old scaffold.toml with init

### Expected
Scaffold supports one release stack, and the schema moves with it, so `init` is how a
project moves onto the current stack. Every command except `init` refuses a schema-0.2.0
`scaffold.toml` (the LEZ v0.3 stack) with one line that names the schema and says to run
`logos-scaffold init`, naming the target stack (LEZ v0.4.1, spel v0.8.1, basecamp 0.4.2).
`init` rewrites the file in place, keeping comments and key order: it bumps
`[scaffold].version` to `0.3.0`, re-pins every `[repos.*]` on a scaffold default source to
the current release, re-pins a captured `delivery_module` dependency, and removes
`[circuits]` and `[framework.idl]` / `[framework].version`. It prints one `  - ` line per
change, and a `  ! ` hint for a pin on another source (a fork), which it leaves alone. When
the project's own Cargo manifests still depend on another LEZ (they always do after a
migration: `init` does not touch code), it adds a `  ! ` hint naming those dependencies and
what to do, and `doctor`'s `project code targets the LEZ pin` row warns the same way. It
writes `scaffold.toml.bak` unless `--no-backup` is passed. Re-running `init` on a current
file leaves it unchanged. Anything older than 0.2.0, and a `lez-framework` project, is
refused with a pointer to what to do instead.

### Preconditions
A copy of a CREATE-001 project (no build needed).

### Steps
1. Make a 0.2.0 project: best, create one with scaffold 0.5.x (`cargo install
   logos-scaffold --version 0.5.0 --root /tmp/lgs05; /tmp/lgs05/bin/lgs new legacy`); its
   `scaffold.toml` has `[circuits]`, `[framework.idl]` and the LEZ v0.2.4 pins, and its
   `Cargo.toml` depends on LEZ v0.2.4. Add a comment line to `scaffold.toml`. (Without 0.5.x:
   in a copy of a CREATE-001 project set `[scaffold].version = "0.2.0"`, an older
   `[repos.lez].pin`, a `[circuits]` table, and an older `rev` on the LEZ deps in
   `Cargo.toml`.)
2. `"$SCAFFOLD_BIN" doctor --json; echo "exit=$?"`
3. `"$SCAFFOLD_BIN" init --dry-run; ls scaffold.toml.bak`, then
   `"$SCAFFOLD_BIN" init && diff scaffold.toml.bak scaffold.toml`
4. `shasum scaffold.toml > /tmp/mig.sha && "$SCAFFOLD_BIN" init && shasum -c /tmp/mig.sha`
5. Set `[scaffold].version = "0.1.0"`, then `"$SCAFFOLD_BIN" init; echo "exit=$?"`. Restore.

### Success criteria
- Step 2 exits non-zero with the `schema "0.2.0" … Run \`logos-scaffold init\`` line, and no
  JSON is mixed in.
- Step 3's dry run writes nothing (`ls` finds no `.bak`), lists every change, and already
  prints the `!` line naming the old LEZ revision in `Cargo.toml`: the preview is what people
  read before applying, so it must say the code is not migrated.
- After step 3 the version is `0.3.0`, `[repos.lez].pin` and `[repos.spel].pin` are v0.4.1's
  and v0.8.1's commits, `[circuits]` is gone, the comment survives and `.bak` exists. `init`
  printed a line per change, and a `!` line naming the old LEZ revision in `Cargo.toml`.
  `doctor` (now parseable) shows `project code targets the LEZ pin` as WARN.
- Step 4 succeeds and leaves `scaffold.toml` byte-identical.
- Step 5 exits non-zero, names `0.1.0`, and points at `logos-scaffold 0.5.x` or `lgs new`.

### Notes
Migration rewrites the config only. The project's Rust code still targets the old LEZ: a
default-template project needs its runners and guests ported to LEZ v0.4 (or regenerated
with `lgs new`). The old wallet is from another chain, so run `lgs localnet reset
--reset-wallet --yes` then `lgs setup` afterwards.
