pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Schema version persisted as `[scaffold].version` in `scaffold.toml`.
/// Bumped when the file's section/field shape changes in a way that requires
/// a one-shot migration through `init`. Parsers reject any other value with
/// a targeted error pointing at `init`.
pub(crate) const SCAFFOLD_TOML_SCHEMA_VERSION: &str = "0.2.0";
/// Default `source` for `[repos.lez]`. Single field — `url` was dropped in
/// the 0.2.0 schema after audit confirmed `LEZ_URL == lez.source` in every
/// production code path.
pub(crate) const LEZ_SOURCE: &str = "https://github.com/logos-blockchain/logos-execution-zone.git";
pub(crate) const SPEL_SOURCE: &str = "https://github.com/logos-co/spel.git";

/// Two-form git pin: SHA (used in scaffold.toml `[repos.*].pin` and in
/// `check_repo` git-head comparisons) plus tag (used by `check_spel_lez_alignment`
/// and by user-project Cargo.toml git-dep substitution).
pub(crate) struct GitRef {
    pub(crate) sha: &'static str,
    pub(crate) tag: &'static str,
}

// Cross-framework invariant: DEFAULT_SPEL must point at a spel commit
// whose `spel-cli/Cargo.toml` vendors LEZ at the same ref as DEFAULT_LEZ.
// Otherwise spel's sequencer-RPC client speaks a different protocol than
// scaffold's own wallet/sequencer build. `check_spel_lez_alignment` in
// `commands/doctor.rs` enforces this at runtime — re-run `doctor` after
// bumping either pin.
pub(crate) const DEFAULT_LEZ: GitRef = GitRef {
    sha: "47eba256479f6f785acbd138834340703cd03401",
    tag: "v0.2.4",
};
pub(crate) const DEFAULT_SPEL: GitRef = GitRef {
    sha: "4107dcb14ec0eb64e9e80a9691a3df0b9acd3c2b",
    tag: "v0.7.0",
};

/// `logos-blockchain-circuits` GitHub release version that contains the
/// proving/verification keys and witness generators every
/// `logos-blockchain-{pol,poc,poq,zksign}` build script reads at compile time
/// via `logos-blockchain-circuits-utils::circuits_dir()`.
///
/// A mismatched circuits release silently produces incompatible verifier
/// keys, so bump this in lock-step with `DEFAULT_LEZ` (match the
/// `circuitsVersion` its `flake.lock` resolves to).
///
/// Default for `[circuits].version`. Materialised on demand into the
/// project's `[circuits].install_dir` (default `.scaffold/circuits`) by
/// `circuits::ensure_circuits_for_project`. Override by setting
/// `LOGOS_BLOCKCHAIN_CIRCUITS` to a populated checkout; the env var
/// short-circuits the download.
pub(crate) const DEFAULT_CIRCUITS_VERSION: &str = "0.4.2";
pub(crate) const LOGOS_BLOCKCHAIN_CIRCUITS_ENV: &str = "LOGOS_BLOCKCHAIN_CIRCUITS";
pub(crate) const CIRCUITS_RELEASE_BASE_URL: &str =
    "https://github.com/logos-blockchain/logos-blockchain-circuits/releases/download";

/// A default-template guest that tail-calls another guest by a program id
/// hardcoded in its source.
pub(crate) struct TailCallTarget {
    /// Calling guest, under `methods/guest/src/bin/`.
    pub(crate) caller_file: &'static str,
    /// The `&str` const in the caller holding the callee's id, as hex.
    pub(crate) const_name: &'static str,
    /// The callee guest program.
    pub(crate) callee: &'static str,
    /// The callee's id from a deterministic (`[build].guest = "docker"`)
    /// build at the pinned LEZ. `new` writes it so the default build usually
    /// needs no rebuild; `build` replaces it whenever the built callee differs.
    /// Only a best-effort snapshot: the template's guest has no `Cargo.lock`,
    /// so the container resolves dependencies from crates.io at build time and
    /// the id moves whenever a dependency publishes a new version (#315). The
    /// guest-reproducibility workflow warns when it has drifted.
    pub(crate) docker_program_id: &'static str,
}

pub(crate) const TAIL_CALL_TARGETS: &[TailCallTarget] = &[
    TailCallTarget {
        caller_file: "simple_tail_call.rs",
        const_name: "HELLO_WORLD_PROGRAM_ID_HEX",
        callee: "hello_world",
        docker_program_id: "5e2e8756307d9bfd79b2c9bcbd00039d28ba3bcec4cc241ae28bcb8e203d7f70",
    },
    TailCallTarget {
        caller_file: "tail_call_with_pda.rs",
        const_name: "HELLO_WORLD_WITH_AUTHORIZATION_PROGRAM_ID_HEX",
        callee: "hello_world_with_authorization",
        docker_program_id: "5445207090a8dd29aa429956c3f9dd0fe631679d53f9b6036c0e330941c05a4a",
    },
];
pub(crate) const DEFAULT_WALLET_PASSWORD: &str = "logos-scaffold-v0";
/// Env vars naming the wallet home directory for wallet subprocesses. LEZ
/// v0.2.0 renamed the variable to `LEE_WALLET_HOME_DIR`; earlier pins read
/// `NSSA_WALLET_HOME_DIR`. Scaffold sets both on every wallet invocation that
/// touches the wallet home, so the binary from either pin targets the project
/// wallet — a v0.2.0 wallet that only sees the old name silently falls back to
/// `~/.lee/wallet` (scaffold#240). `doctor`'s `wallet --version` probe is the
/// one deliberate exception: it reads no wallet state.
///
/// Every name is set to the *same* path, so the order of this list is not
/// significant. If a future pin ever reads two of these with different
/// meanings, that stops being true and the callers of
/// [`crate::commands::wallet_support::set_wallet_home_env`] need revisiting.
/// When upstream renames the variable again: add the new name, keep the old
/// one, never swap.
pub(crate) const WALLET_HOME_ENV_VARS: &[&str] = &["NSSA_WALLET_HOME_DIR", "LEE_WALLET_HOME_DIR"];
pub(crate) const WALLET_CONFIG_REL_PATH: &str = "wallet/configs/debug/wallet_config.json";
pub(crate) const WALLET_CONFIG_NESTED_REL_PATH: &str =
    "lez/wallet/configs/debug/wallet_config.json";
pub(crate) const WALLET_CONFIG_REL_PATHS: &[&str] =
    &[WALLET_CONFIG_NESTED_REL_PATH, WALLET_CONFIG_REL_PATH];
pub(crate) const WALLET_BIN_REL_PATH: &str = "target/release/wallet";
pub(crate) const FRAMEWORK_KIND_DEFAULT: &str = "default";
/// `framework.kind` of projects made with the removed `lez-framework` template
/// (scaffold ≤ 0.4.0). Kept so those projects still build through scaffold's
/// own IDL/client pipeline. Nothing creates this kind any more: `new
/// --template lez-framework` is a deprecated alias that writes
/// `FRAMEWORK_KIND_SPEL` ("spel").
pub(crate) const FRAMEWORK_KIND_LEZ_FRAMEWORK: &str = "lez-framework";
pub(crate) const FRAMEWORK_KIND_SPEL: &str = "spel";
pub(crate) const DEFAULT_FRAMEWORK_VERSION: &str = "0.1.0";
pub(crate) const DEFAULT_FRAMEWORK_IDL_SPEC: &str = "lssa-idl/0.1.0";
pub(crate) const DEFAULT_FRAMEWORK_IDL_PATH: &str = "idl";
pub(crate) const SEQUENCER_BIN_REL_PATH: &str = "target/release/sequencer_service";
/// Project-relative directory holding the Risc0 guest crate (`methods/Cargo.toml`,
/// `methods/guest/...`). Shared between the build side (`build_methods_guests`),
/// which compiles the manifest, and the deploy side, which discovers the resulting
/// `.bin` artefacts under the canonical workspace `target/riscv-guest/...` layout
/// or the supported sub-crate `methods/target/...` compatibility layout.
pub(crate) const METHODS_DIR: &str = "methods";
/// `[package.metadata.risc0].methods` entry every risc0 template ships, and the
/// fallback when `methods/Cargo.toml` declares none. Values are paths relative
/// to `methods/`.
pub(crate) const DEFAULT_RISC0_METHODS_ENTRY: &str = "guest";
/// Docker image tag scaffold pins for the deterministic guest build
/// (`risczero/risc0-guest-builder:<tag>`). The tag fixes the guest Rust
/// toolchain, so it is part of what makes the emitted ELF — and therefore the
/// `program_id` derived from it — reproducible across machines.
///
/// Verified in CI: this image reports `rustc 1.97.0-dev (e638c6cfe 2026-07-15)`,
/// the same compiler build as rzup's `v1.97.0` toolchain, so the container and
/// a local `rzup install rust` agree. The Guest Build Reproducibility workflow
/// re-prints the image's `rustc --version` on every run rather than leaving
/// anyone to infer it from the tag string.
///
/// **Passing this explicitly is the whole point.** `risc0-build`'s own
/// `DEFAULT_DOCKER_TAG` is `r0.1.88.0`, whose rustc is 1.88 — too old for the
/// template's dependency graph. Anyone running `cargo risczero build` by hand
/// without exporting `RISC0_DOCKER_CONTAINER_TAG` silently gets that image and
/// an MSRV error that reads like a scaffold bug. Scaffold always sets the
/// variable (`deterministic_guest_command`), which is what keeps the pin real.
///
/// Bumping this changes every `program_id` the project produces. Projects
/// override it with `[build].risc0_docker_tag` in `scaffold.toml`; the same
/// value reaches risc0 through `RISC0_DOCKER_CONTAINER_TAG`.
pub(crate) const DEFAULT_RISC0_DOCKER_TAG: &str = "r0.1.97.0";
/// Project-relative `CARGO_TARGET_DIR` for the deterministic guest build.
/// `cargo risczero build` emits into `<this>/riscv32im-risc0-zkvm-elf/docker/`.
/// Kept out of the workspace `target/riscv-guest/` tree that
/// `risc0_build::embed_methods()` owns so the two build modes never write to
/// the same directory, and so a mode switch can clear one without touching the
/// other. Also a `deploy`-side search root — see `GUEST_BIN_SEARCH_ROOTS`.
pub(crate) const GUEST_DOCKER_TARGET_DIR: &str = "target/riscv-guest-docker";
pub(crate) const SEQUENCER_CONFIG_REL_PATH: &str =
    "sequencer/service/configs/debug/sequencer_config.json";
pub(crate) const SEQUENCER_CONFIG_NESTED_REL_PATH: &str =
    "lez/sequencer/service/configs/debug/sequencer_config.json";
pub(crate) const SEQUENCER_CONFIG_REL_PATHS: &[&str] =
    &[SEQUENCER_CONFIG_NESTED_REL_PATH, SEQUENCER_CONFIG_REL_PATH];
pub(crate) const SPEL_BIN_REL_PATH: &str = "target/release/spel";
/// FFI/client code generator. A separate binary from `spel` — there is no
/// `spel ffi-gen` subcommand; the scaffolded Makefile shells out to this.
pub(crate) const SPEL_CLIENT_GEN_BIN_REL_PATH: &str = "target/release/spel-client-gen";
/// Default seconds to wait for the sequencer to become ready when `lgs run`
/// has to start localnet itself. Cold first runs (fresh repo clone, cold
/// nix/cargo caches) routinely overshoot the previous 20s ceiling. Override
/// per invocation with `lgs run --localnet-timeout <SECS>`.
pub(crate) const DEFAULT_RUN_LOCALNET_TIMEOUT_SEC: u64 = 120;
/// Default `source` for `[repos.basecamp]`. Built via `nix build .#app`,
/// hence `BASECAMP_ATTR = "app"`.
pub(crate) const BASECAMP_SOURCE: &str = "https://github.com/logos-co/logos-basecamp.git";
pub(crate) const BASECAMP_ATTR: &str = "app";
/// Basecamp commit pin — `logos-basecamp` tag `0.4.0-rc.3`, the only basecamp
/// release scaffold supports (ADR "Scaffold Supports One Basecamp Release").
/// Projects can override via `[repos.basecamp].pin` in `scaffold.toml`, but
/// scaffold's launcher, bundled-module and env-var knowledge is 0.4.0-rc.3's.
///
/// Bumping this pin is never a one-line change: the basecamp release locks a
/// `logos-package-manager` rev, and scaffold's `lgpm` CLI must match it (see
/// [`DEFAULT_LGPM_PIN`]) because that same rev is the library the app uses to
/// scan what `lgpm` installed. Companion pins in [`BASECAMP_DEPENDENCIES`] and
/// the bundled-module list in [`BASECAMP_PREINSTALLED_MODULES`] are derived
/// from the release too. ADR "Basecamp Pin Bumps Move as a Set" records the
/// rule. The pins this one replaced are kept in [`RETIRED_BASECAMP_PIN_SETS`]
/// so `basecamp setup` can move projects off them.
pub(crate) const DEFAULT_BASECAMP_PIN: &str = "5f8d8314a9886ef705cb08b51dc722954ae02eec";
/// The release tag [`DEFAULT_BASECAMP_PIN`] points at, for user-facing text.
pub(crate) const DEFAULT_BASECAMP_RELEASE: &str = "0.4.0-rc.3";
/// The `logos-module-builder` release whose SDK set matches
/// [`DEFAULT_BASECAMP_PIN`]: basecamp 0.4.0-rc.3 links `logos-protocol`
/// `9d59f5de` and `logos-cpp-sdk` `05e14426`, which is the set module-builder
/// `0.3.3` builds against (its cpp-sdk `3bf5365c` differs only by a reverted
/// change). Named in hints and docs as the tooling to build modules with.
pub(crate) const DEFAULT_MODULE_BUILDER_RELEASE: &str = "0.3.3";
pub(crate) const BASECAMP_PROFILE_ALICE: &str = "alice";
pub(crate) const BASECAMP_PROFILE_BOB: &str = "bob";
/// Relative path (under the project root) to the per-profile XDG tree root.
pub(crate) const BASECAMP_PROFILES_REL: &str = ".scaffold/basecamp/profiles";
/// Subdirectories of the project root that `basecamp install` auto-discovery
/// never descends into when probing for `.lgx`-producing flakes. Hidden dirs
/// (those starting with `.`) are skipped separately and are not listed here.
/// The configured `cache_root` is prepended at call sites — it's dynamic.
pub(crate) const BASECAMP_AUTODISCOVER_SKIP_SUBDIRS: &[&str] =
    &["target", "node_modules", "result"];
/// Path under `XDG_CONFIG_HOME` / `XDG_DATA_HOME` / `XDG_CACHE_HOME` where
/// basecamp reads and writes its user state. The Qt application name is
/// `LogosBasecamp` on both stacks; the dev (`#app`) build appends `Dev` to its
/// data directory (`LogosBasecampPaths.h`) so it can sit next to an installed
/// release: dev → `LogosBasecampDev`, portable (`#bin-*`) → `LogosBasecamp`.
pub(crate) const BASECAMP_XDG_APP_SUBPATH_DEV: &str = "Logos/LogosBasecampDev";
pub(crate) const BASECAMP_XDG_APP_SUBPATH_PORTABLE: &str = "Logos/LogosBasecamp";

/// Name of basecamp's entry point on every stack.
///
/// The dev (`#app`) build does not wrap its Qt binary in place (`wrapQtApps`
/// is skipped so the process name stays `LogosBasecamp` for the macOS Dock):
/// `bin/LogosBasecamp` is a `/bin/sh` launcher that exports `QT_PLUGIN_PATH` /
/// `QML2_IMPORT_PATH` / `LD_LIBRARY_PATH` and then `exec`s the hidden
/// `bin/.LogosBasecamp`. The Linux portable bundle (`nix-bundle-dir`) uses the
/// same name for its own launcher over `bin/.LogosBasecamp.elf`, and the macOS
/// bundle keeps it as `LogosBasecamp.app/Contents/MacOS/LogosBasecamp`.
///
/// Two call sites depend on that naming and must not drift apart:
/// `resolve_basecamp_binary` probes for it, and `basecamp_comm_candidates` maps
/// it onto the names the live process actually reports.
pub(crate) const BASECAMP_BIN: &str = "LogosBasecamp";

/// Env var naming basecamp's data-tree root, i.e. the directory it loads user
/// modules and UI plugins from (`LogosBasecampPaths.h::baseDirectory()`; the
/// app's own `--user-dir` flag is a front end for it). The value is used
/// as-is — no `Dev` suffix, no relative-path resolution — which is why
/// `launch` always writes an absolute path.
///
/// Set on **every** host and stack by `launch`. Without it basecamp resolves
/// its base directory from `QStandardPaths::AppDataLocation`, which on macOS
/// ignores `XDG_DATA_HOME` entirely, so `alice` and `bob` would collapse onto
/// the shared `~/Library/Application Support/Logos/LogosBasecamp[Dev]` tree. On
/// Linux the value written is the same path `XDG_DATA_HOME` already implies,
/// so setting it there is a no-op that keeps one code path for both platforms.
pub(crate) const BASECAMP_MODULE_ROOT_ENV_VAR_USER_DIR: &str = "LOGOS_USER_DIR";

/// Subdirectories basecamp creates under its base directory
/// (`LogosBasecampPaths.h`). `modules` / `plugins` hold what `lgpm` installs;
/// `module_data` holds per-module persisted state and `logs` the app's own
/// session logs. All four live inside the tree `launch` scrubs, so none of
/// them survive a relaunch — that is the clean-slate contract, surfaced by
/// `basecamp paths` so it is visible rather than surprising.
pub(crate) const BASECAMP_BASE_DIR_MODULES: &str = "modules";
pub(crate) const BASECAMP_BASE_DIR_PLUGINS: &str = "plugins";
pub(crate) const BASECAMP_BASE_DIR_MODULE_DATA: &str = "module_data";
pub(crate) const BASECAMP_BASE_DIR_LOGS: &str = "logs";

/// `[repos.basecamp].attr` values that select the portable distribution stack.
/// Anything else (including unrecognised attrs) is treated as dev.
pub(crate) const BASECAMP_PORTABLE_ATTRS: &[&str] =
    &["bin-macos-app", "bin-appimage", "bin-bundle-dir"];

/// Default `source` / `pin` / `attr` for `[repos.lgpm]`. The `lgpm` CLI
/// lives in a separate repo (`logos-package-manager`) from basecamp; pin
/// alongside basecamp so dogfooding is reproducible. Built via
/// `nix build <source>/<pin>#<attr>`.
///
/// Pinned to the exact `logos-package-manager` rev that
/// [`DEFAULT_BASECAMP_PIN`] locks. That is not a stylistic choice: basecamp
/// embeds `logos-package-manager-module`, which builds against the same rev
/// and is what scans and loads the modules our `lgpm` CLI wrote into the
/// profile. Pinning both sides to one rev keeps the writer and the reader
/// byte-identical, so a bump on either side must move this too.
///
/// This rev also validates `.lgx` structure and Merkle content hashes on
/// install under every signature policy (`--allow-unsigned` relaxes only the
/// signature requirement), re-checks the extracted tree before swapping it in,
/// and writes the `manifest.json` basecamp re-hashes the installed files
/// against before it loads them. Packages built
/// by `logos-module-builder` 0.2.x and later / `nix-bundle-lgx` carry those
/// hashes; tutorial-era packages do not and are rejected with
/// `Missing content hashes in manifest`. An *older* `lgpm` in turn rejects
/// packages from newer tooling (`Forbidden root entry: assets` — the icon
/// directory `logos-module-builder` 0.3.x ships). `basecamp install` turns
/// both failures into targeted hints rather than silently disabling
/// validation.
pub(crate) const LGPM_SOURCE: &str = "github:logos-co/logos-package-manager";
pub(crate) const DEFAULT_LGPM_PIN: &str = "88fd48e985fb566b2dfd50b1a5b69b3264a7125e";
/// Dev stack (accepts `<host>-dev` `.lgx` variants).
pub(crate) const LGPM_ATTR: &str = "cli";
/// Portable stack (accepts bare `<host>` `.lgx` variants).
pub(crate) const LGPM_ATTR_PORTABLE: &str = "cli-portable";

/// Scaffold-level default pins for runtime companion modules that basecamp
/// does NOT bundle (listed in the Package Manager UI catalog but shipped as
/// portable-only, so dev basecamp can't load them). When
/// `basecamp modules` auto-discovery walks a project's `metadata.json` and
/// finds a dep in this table, it captures the pinned flake ref into
/// `[modules]` so `install` builds and installs the dev variant.
///
/// Keyed by the module name as it appears in `metadata.json` `dependencies`.
/// Paired conceptually with `DEFAULT_BASECAMP_PIN` — when basecamp bumps, revisit
/// these pins to stay ABI-compatible. Projects override a default by capturing
/// an explicit `[modules.<name>]` entry in `scaffold.toml`.
///
/// See the upstream issue tracking a proper `logos-modules` release pin:
/// <https://github.com/logos-co/logos-basecamp/issues/167>. Once that lands
/// scaffold can derive this table from basecamp's own manifest rather than
/// carrying an opinion.
pub(crate) const BASECAMP_DEPENDENCIES: &[(&str, &str)] = &[
    // `logos-delivery-module` tag `v0.4.0-rc.4` (`ad7a5c31…`, 2026-11-30).
    //
    // Three constraints pick this rev. It must expose `packages.<sys>.lgx` (the
    // resolver's contract); its `.lgx` must carry the Merkle content hashes
    // that the `lgpm` rev in [`DEFAULT_LGPM_PIN`] validates on install; and
    // basecamp must load it with nothing but what it bundles. `v0.4.0-rc.5`
    // fails the last one: it makes `rln_module` a required dependency, and
    // basecamp ships no RLN module. `rc.4` still lists `rln_module` under
    // `optional_dependencies`. It is built with `logos-module-builder` 0.3.1
    // (protocol `8bbc027c`), older than basecamp's own SDK set; basecamp
    // 0.4.0-rc.3 bundles modules built on that protocol rev and older, so the
    // wire format is compatible (no delivery rev on module-builder 0.3.3
    // exists yet). The pins it replaced are in [`RETIRED_DEPENDENCY_FLAKES`].
    //
    // Per-project overrides in `[modules.<name>]` take precedence, and
    // `basecamp modules` auto-discovery prefers any matching input found in the
    // project's own `flake.lock` over this table (so a project's own pin
    // always wins).
    (
        "delivery_module",
        "github:logos-co/logos-delivery-module/ad7a5c3164d772bff28db1dcd1e104fb76e41bfd#lgx",
    ),
    // Additional companions added on demand as real projects declare them
    // (`storage_module` is bundled since basecamp 0.4.0). Keeping the starter set small avoids surprising
    // users with unnecessary companion builds.
];

/// Modules basecamp ships itself. These must NEVER be captured as dependencies
/// by the auto-discovery walk — basecamp provides them, so a project that
/// declares one as a dep needs no flake ref for it.
///
/// Basecamp installs these at *build* time into `$out/modules` and
/// `$out/plugins` next to the binary and reads them from there, so they never
/// appear in a profile's `modules/`. The names are the `metadata.json` `name`
/// of each bundled package, not the repo or flake name. 0.3.0 folded `main_ui`
/// into the app and added `modules_state` (the module lifecycle registry);
/// 0.4.0 added `intents_module` (the intent broker basecamp presents),
/// `app_manager_ui` (the App Manager split out of the Package Manager UI) and
/// `storage_module` (the storage node the package downloader asks for).
///
/// Kept in sync manually with the release's `installedDev` list in
/// `<basecamp>/flake.nix`. When bumping [`DEFAULT_BASECAMP_PIN`], diff that
/// list and confirm against the built `$out/modules` + `$out/plugins`.
pub(crate) const BASECAMP_PREINSTALLED_MODULES: &[&str] = &[
    "app_manager_ui",
    "capability_module",
    "intents_module",
    "modules_state",
    "package_downloader",
    "package_manager",
    "package_manager_ui",
    "storage_module",
];

/// Module names earlier basecamp releases bundled that are no longer packages
/// in the release scaffold supports, with why. A project module that still
/// declares one as a dependency gets a targeted error from `basecamp modules`
/// (no flake exists to capture) instead of the generic unresolved-dependency
/// fixes; as an optional dependency it is skipped with a note.
pub(crate) const RETIRED_PREINSTALLED_MODULES: &[(&str, &str)] = &[
    (
        "main_ui",
        "basecamp 0.3.0 folded the shell UI into the app; it is not a package any more",
    ),
    (
        "counter",
        "basecamp 0.2.x stopped bundling this example module",
    ),
    (
        "counter_qml",
        "basecamp 0.2.x stopped bundling this example module",
    ),
    (
        "webview_app",
        "basecamp 0.2.x stopped bundling this example app",
    ),
];

/// Default `(basecamp, lgpm)` pin pairs earlier scaffold releases wrote into
/// `scaffold.toml` (`new` / `init` / `basecamp setup` persist the literal
/// default). Scaffold supports only the release in [`DEFAULT_BASECAMP_PIN`],
/// so `basecamp setup` moves a project still carrying one of these *exact*
/// pairs to the current pair, and `basecamp doctor` warns until it has. The
/// match is on revs, not provenance: a deliberate pin to one of these is moved
/// too. A pair that matches neither side of a retired default is left alone.
pub(crate) const RETIRED_BASECAMP_PIN_SETS: &[(&str, &str, &str)] = &[
    // (release label, basecamp pin, lgpm pin)
    (
        "0.3.0",
        "bbe5da0e038ef19095690f4164a8ddaab0915821",
        "d3af2972f51d9c542537d80d60ad8d20282ddcd1",
    ),
    (
        "0.2.3",
        "aa237766baf61404e12da86b7303cb41065464c9",
        "202af6fa0f0f4493bc59c8a609dff9326f78a18d",
    ),
    (
        "v0.1.1",
        "a746cdbc521f72ee22c5a4856fd17a9802bb9d69",
        "e5c25989861f4487c3dc8c7b3bc0062bcbc3221f",
    ),
];

/// `[modules.<name>].flake` values `basecamp modules` captured from earlier
/// [`BASECAMP_DEPENDENCIES`] tables. They were written into `scaffold.toml`
/// verbatim, so a pin bump alone never reaches them; `basecamp setup` rewrites
/// an entry whose flake is *exactly* one of these to the current default.
pub(crate) const RETIRED_DEPENDENCY_FLAKES: &[(&str, &str)] = &[
    (
        "delivery_module",
        "github:logos-co/logos-delivery-module/f8ad93e9dad006641c5b26e2626fc43b2756853c#lgx",
    ),
    (
        "delivery_module",
        "github:logos-co/logos-delivery-module/3258cdb0132e37228aa2519e0c01c0e7429a20dd#lgx",
    ),
    (
        "delivery_module",
        "github:logos-co/logos-delivery-module/1fde1566291fe062b98255003b9166b0261c6081#lgx",
    ),
];
