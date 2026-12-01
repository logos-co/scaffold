# Basecamp Module Requirements

`logos-scaffold basecamp` provides `setup`, `modules`, `install`, `launch`, `develop`, `build`, `build-portable`, `run`, `doctor`, `paths`, and `docs`. This document defines the module-project compatibility contract shared by those workflows. If your project satisfies the rules below, commands that consume the captured module set will resolve, build, and install your `.lgx` artefacts into the pre-seeded `alice` and `bob` profiles automatically. `build-portable` additionally targets the `lgx-portable` flake output for hand-loading into a basecamp AppImage.

## Hard requirements

1. **`scaffold.toml` at the project root.** Basecamp commands refuse to run outside a scaffold project. Run `logos-scaffold init` once if you don't have one.

2. **`basecamp setup` must have been run once** in the project. It pins the basecamp repo, builds the `basecamp` + `lgpm` binaries, and seeds the `alice` / `bob` profile directories under `.scaffold/basecamp/profiles/`. `install` and `launch` will emit a targeted hint if you skip this. Scaffold supports basecamp 0.4.0-rc.3 only: a project still carrying a default pin set an earlier scaffold wrote (basecamp 0.3.0, 0.2.3 or v0.1.1, their `lgpm` pins, or a captured default `delivery_module` flake) is moved to the current defaults by `setup`, which rewrites `scaffold.toml` first and then prints one line per rewritten value. The match is on the exact retired revs, not on who wrote them: a pin that equals a retired default is moved even if you set it deliberately, and any other pin is left alone. Once a commit pin has been built, re-running `setup` reuses that build instead of re-evaluating the basecamp flake (evaluation alone needs several GB of RAM).

3. **At least one `flake.nix`** that exposes a `.lgx` package:
   - Either at the project root, or
   - In one or more immediate sub-directories (one per sub-flake).

4. **Each such flake must expose `packages.<system>.lgx`** — the convention `logos-module-builder` has established since `tutorial-v1` and still emits in its 0.3.x releases (where it is implemented on top of [`nix-bundle-lgx`](https://github.com/logos-co/nix-bundle-lgx)).
   - If a flake only exposes `packages.<system>.lgx-portable`, the resolver fails explicitly with a hint — it will not silently fall back. Expose `lgx` or pass `--flake <ref>#lgx-portable` on the command line to opt in.
   - If no flake exposes any `.lgx` attribute, the resolver fails with a generic hint pointing at `--path` / `--flake`.

5. **The module should be built by `logos-module-builder` 0.3.3** (or `nix-bundle-lgx` applied to your `#lib` output against the same SDK set). Scaffold supports only basecamp 0.4.0-rc.3, and three things follow from that. At install time, scaffold's pinned `lgpm` validates package structure and Merkle content hashes under every signature policy (`--allow-unsigned` no longer skips it); packages from tutorial-era tooling carry no hashes and fail with `Missing content hashes in manifest`, and `basecamp install` adds a hint naming the rebuild. At load time, basecamp re-hashes every package `lgpm` installed against the `manifest.json` written beside it and refuses one whose files changed after install, so do not edit files inside a profile's `modules/` or `plugins/` — rebuild and re-run `basecamp install` (or `launch`, which reinstalls). And the runtime: module-builder 0.3.3 locks the `logos-protocol` rev basecamp 0.4.0-rc.3 links (`9d59f5de`). Basecamp itself bundles modules built with module-builder 0.3.0 and 0.3.1, so packages from those releases load too; a module from module-builder 0.2.x links an older protocol/SDK and may install cleanly but have its calls refused once loaded. Downgrading `[repos.lgpm].pin` is not a workaround for any of this: the basecamp the pin builds embeds the same validating library.

   Three packaging rules come with that tooling and are worth knowing before you hit them:
   - a `ui_qml` package must ship a **256×256 PNG icon** (bundled to `assets/icon.png` at the package root),
   - `main` / `view` entries in `metadata.json` must point at files that actually exist in the built variant — validation now rejects a manifest that names a missing entry point rather than failing later at load time, and
   - with module-builder 0.3.3, every name in a core module's `dependencies` must be a flake input of that module that publishes a LIDL contract (`packages.<system>.lidl`, which any module built by module-builder 0.3.1 or later has) — otherwise the build stops with `lists dependencies that publish no LIDL contract`. That holds for modules basecamp bundles too (`storage_module`). Declaring the input also gives `basecamp modules` the locked rev to capture (step 3 below).

## The captured module set — `[modules]` in scaffold.toml

The set of modules that `basecamp install` / `launch` / `build-portable` will act on lives in `scaffold.toml` as one sub-section per module, keyed by `module_name`:

```toml
[modules.tictactoe]
flake = "path:/abs/tictactoe#lgx"
role = "project"

[modules.delivery_module]
flake = "github:logos-co/logos-delivery-module/1fde1566291fe062b98255003b9166b0261c6081#lgx"
role = "dependency"
```

- **`module_name` is the key** and matches the identifier used in other sources' `metadata.json` `dependencies` array. For `tictactoe_ui`'s manifest to declare `"dependencies": ["tictactoe", "delivery_module"]`, both names must appear as keys here.
- **`role = "project"`** — a module the developer is building locally. `build-portable` attr-swaps these to `#lgx-portable`.
- **`role = "dependency"`** — a runtime companion. `install` / `launch` load them into the profile; `build-portable` skips them (the target AppImage provides its own).

`basecamp modules` is the primary automated writer of this section, but the table is also fully hand-authorable. The file stays human-editable — edit a generated entry to correct it, or write the entire table by hand when `basecamp modules` is the wrong fit (see "Hand-authored declarative use" below).

The pre-0.2.0 schema used `[basecamp.modules.<name>]`. Projects still on that layout are rejected at parse time with a hint pointing at `lgs init`; the section has moved to the top-level `[modules.<name>]` namespace.

### How entries get populated

On every `basecamp modules` run (explicit `--flake` / `--path` args or auto-discovery), scaffold derives `module_name` for each source:

- **`path:` flake refs** → read `<path>/metadata.json.name`. Exact, no guessing.
- **`.lgx` file paths** → read the sibling `metadata.json` if present; otherwise fall back to the filename stem and print a one-line assumption note.
- **`github:` / other remote refs** → derive from the repo slug (strip `logos-` prefix, `-` → `_`) and print a one-line assumption note:
  ```
  note: flake `github:logos-co/logos-storage-module/abc#lgx` — assumed module_name = `storage_module`. If wrong, edit `[modules]` in scaffold.toml.
  ```
  Edit the TOML if the guess is wrong — `basecamp modules` is **idempotent**: existing keys are never overwritten on re-run.

Then for each project source's declared `dependencies` and `optional_dependencies`, scaffold resolves a flake ref for any name not already in `[modules]`. Entries may be plain names or basecamp's `{"name": …, "version": …, "signer": …}` objects; only the name is used here (basecamp itself enforces the version range at load time). An object without a `name` is reported and skipped — basecamp refuses to load a module that declares one.

1. **Already keyed in `[modules]`** (any role) → no-op. Whatever you have wins.
2. **Modules basecamp bundles itself** (`app_manager_ui`, `capability_module`, `intents_module`, `modules_state`, `package_downloader`, `package_manager`, `package_manager_ui`, `storage_module`; see `BASECAMP_PREINSTALLED_MODULES` in `src/constants.rs` for the authoritative list) → silent skip, basecamp ships them. Basecamp installs these at build time next to its binary and loads them from there, so they never appear in a profile's `modules/` directory — a profile listing only your own modules is expected, not a failed install. `storage_module` joined the set in 0.4.0: a module that depends on it no longer needs a captured flake for it. (`main_ui` is not in the list: since 0.3.0 the shell UI is part of the app, not a package a module can depend on. A module that still declares `main_ui` — or 0.1.x's `counter`, `counter_qml`, `webview_app` — gets a targeted error telling you to remove it from its `metadata.json`; as an optional dependency it is skipped with a note.)
3. **Declaring source's own `flake.lock`** → if the project source declares an input with the same name, scaffold reads the locked `github:<owner>/<repo>/<rev>` and rewrites to `#lgx`. Preferred path for most projects: whatever rev the module is already building against is, by definition, the rev its IPC clients expect at runtime.
4. **Scaffold-default `BASECAMP_DEPENDENCIES`** → a hardcoded table keyed by module name (currently only `delivery_module`). Last-resort safety net for projects that don't carry the dep as a flake input.
5. **Unresolved** → for a required dependency, `basecamp modules` **fails with a targeted error** naming the dep and both user-side fixes (capture as a project source, or add an explicit `[modules.<name>]` entry with `role = "dependency"`). No silent drop. An unresolved `optional_dependencies` entry is skipped with a `note:` instead — basecamp loads a module without its optional dependencies.

Resolved deps are inserted into `[modules]` with `role = "dependency"`. Re-running `basecamp modules` against the same sources is byte-identical.

Implication for module authors: **declare each runtime dep as a flake input in your module's `flake.nix`**, even if your module doesn't technically build-link against it. It's the cleanest way to give scaffold an authoritative pin (step 3 above) without hitting the scaffold default.

## Local sibling sub-flakes

Multi-flake projects (e.g. a `tictactoe` core plus `tictactoe-ui-cpp` and `tictactoe-ui-qml` sibling flakes) need a way for each sub-flake to resolve its `path:../<sibling>` inputs against the developer's working tree rather than whatever `github:` pin is in its lock.

**Scaffold reads each sub-flake's `flake.nix` to discover its `path:../<sibling>` inputs and emits the matching `--override-input <input_name> path:<abs>` args at both probe and build time.** The input name used in the override is the one declared in `flake.nix` — not the sibling directory name on disk. Directory and input names do not need to match.

Concretely:

- Directory layout `my-module/{tictactoe,tictactoe-ui-cpp,tictactoe-ui-qml}` with `flake.nix` in each.
- `tictactoe-ui-cpp/flake.nix` declares e.g. `inputs.tictactoe_core.url = "path:../tictactoe";` — the input is named `tictactoe_core`, the sibling directory is `tictactoe`.
- Scaffold parses the `flake.nix`, notices the `path:../tictactoe` URL, matches `tictactoe` against the sibling directories on disk, and emits `--override-input tictactoe_core path:/abs/path/to/my-module/tictactoe`.
- At both `basecamp modules` (auto-discovery probe) and `basecamp install` / `build-portable` (the actual build), the same overrides apply; evaluation and build see the same local sibling sources.

Only `path:../<sibling>` inputs are rewritten. `path:./sub`, `github:…`, `git+…` and similar schemes pass through untouched — scaffold has no opinion on them.

### Parser limits

The flake.nix parse is line-level and recognizes `<name>.url = "path:../<sibling>"` and `inputs.<name>.url = "path:../<sibling>"`. Multi-line value forms (e.g. `inputs.x = { url = "…"; flake = false; };` with `url` on its own line inside the nested attrset) are not detected today. If you hit a projects with such a declaration and sibling-override fails, flatten the declaration to the single-line form, or report it and we'll widen the parser.

### Transitive inputs must `follows` the top-level `logos-module-builder`

Multi-sub-flake projects that pull in modules which themselves depend on `logos-module-builder` (e.g. `delivery_module` → `logos-module-builder`) **must** unify that transitive reference onto the project's top-level pin using a `follows` entry.

Without it, your sub-flake's `flake.lock` ends up with two `logos-module-builder` entries: the one you pinned and a second one pulled in transitively (typically off the upstream's `main` branch, which may package modules differently than the release your project builds against). When scaffold then runs `nix build path:<sibling> --override-input <input-name> path:<this-sub-flake>`, nix resolves transitive inputs through **this sub-flake's lock**, and the stale second entry silently wins — builds that work with a direct `nix build .#lgx` fail with opaque errors when invoked through scaffold.

Concrete fix: in each sub-flake that declares both `logos-module-builder` and a module with its own `logos-module-builder` input, add the `follows`:

```nix
# tictactoe/flake.nix (example)
{
  inputs = {
    logos-module-builder.url = "github:logos-co/logos-module-builder/0.3.3";
    delivery_module.url = "github:logos-co/logos-delivery-module/<pinned-rev>";

    # Force delivery_module's transitive `logos-module-builder` to follow our
    # pin. Without this, delivery_module drags in its own module-builder as a
    # second entry in flake.lock. That extra entry silently wins when a UI
    # flake does `--override-input tictactoe path:...` and breaks the
    # local-dev workflow.
    delivery_module.inputs.logos-module-builder.follows = "logos-module-builder";
  };
  # ...
}
```

Symptoms when this is missing:

- `lgs basecamp install` fails inside `nix build` with errors from the other `logos-module-builder` (e.g. `no 'main' field in metadata.json`).
- `cd <sub-flake> && nix build .#lgx` works directly, because the direct build uses the sub-flake's own lock and never dereferences the extra entry.

Apply the same `follows` wiring to every transitive input that *also* pulls in `logos-module-builder`. After adding it, re-run `nix flake update` in that sub-flake and verify `flake.lock` now contains exactly one `logos-module-builder` node (or `logos-module-builder_N` aliases all resolving to the same rev).

This is a limitation of the `logos-module-builder` scaffolding rather than of scaffold, and is expected to be handled automatically upstream in a later release. Whether a given module-builder release still needs it is worth re-checking after a pin bump: the check is the same either way — one `logos-module-builder` node in `flake.lock`.

## Explicit escape hatch

If auto-discovery doesn't capture what you want, name the sources explicitly on `basecamp modules`:

```bash
# Pre-built .lgx file
logos-scaffold basecamp modules --path ./dist/my-module.lgx

# Arbitrary flake refs (remote refs, non-standard attrs)
logos-scaffold basecamp modules --flake github:me/my-module#lgx
logos-scaffold basecamp modules --flake .#some-alt-attr
```

Explicit sources skip root / sub-flake probing entirely. The entries land in `[modules]` exactly as specified, `role = "project"`; re-run `basecamp modules` with different args to replace or extend. `basecamp install` then replays whatever the table captures.

To override a single dependency pin without capturing it as a project source, edit `scaffold.toml` directly:

```toml
[modules.delivery_module]
flake = "github:myfork/logos-delivery-module/abc123#lgx"
role = "dependency"
```

`basecamp modules` preserves the entry on every subsequent run — user intent wins over derived pins.

### Hand-authored declarative use

You can also author the entire `[modules.*]` table by hand, with no `lgs basecamp setup` or `lgs basecamp modules` invocation. `basecamp install`, `basecamp build-portable`, and `basecamp doctor` all read whatever the table captures and don't require an automated writer to have produced it.

Concrete reasons to do this:

- **Drift detection only.** A project that ships its own `install` / `launch` flow (e.g. a distributed-stack project blocked on `lgpm` ↔ `bin-macos-app` variant alignment) can still seed `[modules.*]` entries by hand purely to get `lgs basecamp doctor` drift warnings against pin updates upstream.
- **CI / sandboxed environments** where `lgs basecamp setup` can't or shouldn't run, but the resolved module set is known.
- **Forking an existing module's flake reference** before running `modules` for the first time.

`basecamp modules` re-runs over a hand-authored table are still idempotent and preserve every entry — the automated and hand-authored modes mix freely.

## AppImage testing via `build-portable`

`basecamp install` / `launch` load modules into the scaffold-managed alice/bob profiles. To instead test against a released basecamp **AppImage**, use `build-portable`:

```bash
logos-scaffold basecamp build-portable
# → builds .#lgx-portable for every `role = "project"` entry in [modules]
# → topologically orders by metadata.json dependencies (leaves first,
#   so basecamp can resolve each module's deps before loading it)
# → symlinks the built artefacts into `.scaffold/basecamp/portable/` as
#   `<NN>-<module_name>.lgx` (NN = load-order index) so the AppImage's
#   "install lgx" file picker has browsable, human-named files in the
#   right order — no manual hunting through /nix/store/
# → prints the symlink paths in load order
```

`build-portable` does not touch profiles, `basecamp.state`, or the AppImage itself — it only produces artefacts. Load them into your AppImage in the printed order via its "install lgx" button; scaffold is intentionally unaware of the AppImage's install path.

If you launch a portable basecamp build by hand with `--user-dir <path>` (`LOGOS_USER_DIR` is its env equivalent), the app stores its installed-modules + identity state at `<path>` rather than at its default data root. `build-portable` never sets that — it only produces artefacts — but `launch` does: it exports an absolute per-profile `LOGOS_USER_DIR` pointing at that profile's own module root on every host and stack, because basecamp does not always honor `XDG_DATA_HOME` — on macOS it would otherwise collapse every profile onto the shared `~/Library/Application Support/Logos/LogosBasecamp[Dev]`. So hand-launching with `--user-dir` and `launch`-ing a profile are the same data-tree redirect reached from two entry points, not independent mechanisms: the flag isolates one ad-hoc launch, while `launch` wires the env equivalent per profile so scaffold's isolation under `.scaffold/basecamp/profiles/{alice,bob}/` actually reaches the app. A non-empty `LOGOS_USER_DIR` you declare yourself in `[basecamp.env]` or `[basecamp.profiles.<name>.env]` is honored rather than overwritten — `launch` only rewrites it to absolute against the project root when it is relative. An empty or whitespace-only value is the exception: it counts as unset and is replaced by the profile default (see "Env exported to the basecamp process" below).

The `.scaffold/basecamp/portable/` directory is wiped and recreated on every `build-portable` run, so re-running after you've removed a module via `basecamp modules` doesn't leave stale symlinks behind.

If a flake exposes only `lgx` (not `lgx-portable`), `build-portable` fails with a targeted hint — mirror of the `install` portable-only failure, in reverse.

## Per-profile launch configuration

`launch` defaults to the pre-seeded `alice` / `bob` profiles, but a project can declare its own profiles — with domain names — under `[basecamp.profiles.<name>]` in `scaffold.toml`. Any declared profile launches; unknown profiles are seeded on first launch. When `[basecamp.profiles.*]` is omitted entirely, the `alice` / `bob` default is preserved.

```toml
[basecamp.profiles.maker]
env_file    = ".env"                          # dotenv KEY=VALUE, sourced before `env`
env         = { SWAP_UI_AUTO_ROLE = "maker" }  # per-profile overrides (win over [basecamp.env])
runtime_dir = "/tmp/lgs-maker"                 # see the socket-path budget below
log_file    = ".scaffold/basecamp/profiles/maker/basecamp.log"

[basecamp.profiles.taker]
env_file    = ".env.taker"
env         = { SWAP_UI_AUTO_ROLE = "taker" }
```

- **Env layering** (last writer wins): `[basecamp.env_append]` path joins first, then the per-profile **`env_file`**, then `[basecamp.env]` globals, then the profile's inline **`env`**.
- **`launch --log-file[=PATH]`** tees basecamp's stdout/stderr to the terminal *and* a file (bare `--log-file` → `.scaffold/basecamp/profiles/<profile>/basecamp.log`; overrides `log_file`). Without it, `launch` `exec`s as before.
- **`lgs basecamp paths <profile> [--json]`** prints the resolved per-profile path manifest (xdg dirs, runtime dir, basecamp's `module_root` and its `modules` / `plugins` / `module_data` / `logs` children, `launch.state`, log file, env file) without building or mutating anything.

Everything under `module_root` lives inside the tree `launch` scrubs, so **basecamp's `module_data/` (per-module persisted state) and `logs/` (its own session logs; basecamp writes one timestamped file per launch plus a `basecamp.log` symlink to the newest) do not survive a relaunch**. Basecamp 0.4.0 also keeps `themes/` (Settings → Appearance) and `set-aside/` (copies of its own bundled apps it found in `modules/` or `plugins/` and moved out of the way) there; they are scrubbed the same way. That is the clean-slate contract working as intended — a module that needs state across launches must not keep it there — so `paths` names both directories rather than leaving you to find them.

A project that ships more than one basecamp variant can map the flake attr per host instead of hard-coding one:

```toml
[repos.basecamp.attr]              # scalar `attr = "app"` still works as the fallback
aarch64-darwin = "bin-macos-app"
aarch64-linux  = "bin-appimage"
```

### Env exported to the basecamp process

`launch` sets the variables below on the basecamp child, on top of the environment `lgs` itself inherited (nothing is cleared). `<profile-dir>` is `.scaffold/basecamp/profiles/<profile>/`, and the env layering above can override any of them.

| Variable | Value | Set when |
|---|---|---|
| `XDG_CONFIG_HOME` | `<profile-dir>/xdg-config` | always |
| `XDG_DATA_HOME` | `<profile-dir>/xdg-data` | always |
| `XDG_CACHE_HOME` | `<profile-dir>/xdg-cache` | always |
| `HOME` | `<profile-dir>/home` — kept across launches, like `xdg-config`. For modules that ignore XDG: the storage module keeps its config, data and node key in `$HOME/.logos_storage`, so without this every profile shared one storage identity with each other and with your own basecamp. | always |
| `TMPDIR` | the resolved `runtime_dir` (see below) | always |
| `XDG_RUNTIME_DIR` | the resolved `runtime_dir` | always |
| `WAYLAND_DISPLAY` | `<inherited XDG_RUNTIME_DIR>/<inherited WAYLAND_DISPLAY>` — the compositor socket as an absolute path | only when the inherited `WAYLAND_DISPLAY` is a bare name (such as `wayland-0`) and the inherited `XDG_RUNTIME_DIR` is absolute |
| `LOGOS_PROFILE` | the profile name | always |
| `LOGOS_USER_DIR` | `<profile-dir>/xdg-data/Logos/LogosBasecamp[Dev]` — basecamp's base directory for this profile | always |

`WAYLAND_DISPLAY` is rewritten because of `XDG_RUNTIME_DIR`. Compositors export a bare socket name, and libwayland resolves it against `XDG_RUNTIME_DIR`. Once `launch` points that variable at the private runtime dir, a bare name would refer to a socket that does not exist there. Basecamp's launcher forces `QT_QPA_PLATFORM=wayland` whenever `WAYLAND_DISPLAY` is set, so the app would exit with `Failed to create wl_display` instead of falling back to X11. An absolute `WAYLAND_DISPLAY` is passed through unchanged, and on X11 nothing is set. A `WAYLAND_DISPLAY` declared in `[basecamp.env]` or a profile's `env` still wins, taken as-is.

Module-owned port-override variables are not in this list: no module has published a name yet, so scaffold exports none.

`LOGOS_USER_DIR` is finalized *after* the env layering, so it is the one place a declared value is post-processed rather than simply taken as-is: an absolute value you declared is kept, a relative one is rewritten to absolute against the project root (basecamp reads the variable verbatim, so a relative value would resolve against whatever cwd the app started in), and an empty (or whitespace-only) one is treated as unset and replaced by the profile default.

It is set **always**: without it basecamp resolves its base directory from Qt's `AppDataLocation`, which on macOS ignores `XDG_DATA_HOME` entirely and would collapse every profile onto one shared tree. On hosts that honor XDG the exported value is the same directory `XDG_DATA_HOME` already implies, so it changes nothing there. Basecamp 0.1.x's `LOGOS_DATA_DIR` is no longer exported — 0.4.0 does not read it. Basecamp 0.4.0 also allows one instance per data directory: a second launch against the same `LOGOS_USER_DIR` hands over to the running one and exits. Profiles never share one, so `launch alice` and `launch bob` run side by side.

### The macOS `sun_path == 104` socket-path budget

When a module loads, liblogos opens a Unix-domain socket (a `QLocalServer` named `logos_token_<module>`) under the temp root — `TMPDIR`, which `launch` always sets. macOS caps the full socket path (`sockaddr_un.sun_path`) at **104 bytes**, so a long runtime root overflows it and basecamp aborts module loading with:

```
[SubprocessContainer] Unix socket path too long (122 >= 104)
```

A runtime root inside the profile (`…/.scaffold/basecamp/profiles/<profile>/xdg-tmp`) would be long: for a typical project path plus the `logos_token_<module>` socket name it easily blows the 104-byte budget (108 bytes on Linux). It would also leave a live socket inside the project's flake tree, which `nix build path:<root>#lgx` refuses to copy. So `launch` resolves `runtime_dir` with this precedence on every host, exporting it as both `TMPDIR` and `XDG_RUNTIME_DIR`:

1. **`[basecamp.profiles.<name>].runtime_dir`** if set (project-relative paths are joined to the project root).
2. **`/tmp/lgs-<project-hash>-<profile>`** otherwise — short, outside the project, and distinct per project and per profile. `launch` creates it `0700`.

If you override `runtime_dir` on macOS, keep it short (a `/tmp/…` root is safest) — a deep or project-relative path can still exceed 104 bytes once the socket name is appended.

## Quick checklist

- [ ] `scaffold.toml` exists at the project root.
- [ ] `logos-scaffold basecamp setup` has been run.
- [ ] Each sub-flake exposes `packages.<system>.lgx`.
- [ ] The `.lgx` is built by `logos-module-builder` 0.3.x — 0.3.3 matches basecamp's SDK set exactly — (or `nix-bundle-lgx` against the same SDK set), so it carries the content hashes `lgpm` validates on install and links a protocol basecamp 0.4.0-rc.3 speaks.
- [ ] Nothing edits files inside a profile's installed `modules/` / `plugins/`: basecamp refuses a package whose files changed after install.
- [ ] Sibling sub-flake URLs use the `path:../<sibling-dir>` form, declared on a single `<name>.url = "…"` line (not split across multiple lines inside a nested attrset — parser limitation).
- [ ] Transitive `logos-module-builder` references are unified with a `follows` onto the top-level pin (see "Transitive inputs must `follows` …" above).
- [ ] No project relies on `lgx-portable` as the only output without passing `--flake` explicitly.
- [ ] On macOS, the per-profile `runtime_dir` stays short enough that `<runtime_dir>/logos_token_<module>_<pid>` fits the 104-byte `sun_path` budget (the `/tmp/lgs-<project-hash>-<profile>` default does; a custom override must too).
