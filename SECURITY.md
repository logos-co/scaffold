# Security Model

## Development-Only Wallet Material

`logos-scaffold` is designed for local standalone development flows.

- Wallet home: `.scaffold/wallet`
- Default wallet state: `.scaffold/state/wallet.state`
- Localnet address: `http://127.0.0.1:3040`

Do not use scaffold-generated wallets or keys for real funds or production environments.

## Local Wallet Password

The project wallet (`.scaffold/wallet/`) is a local development wallet. By default scaffold
creates it with an **empty** storage password, which the LEZ wallet treats as "unencrypted":
the keys sit in plain form under `.scaffold/wallet/`, and the template's example runners open
the wallet without a prompt.

To encrypt it, set a password before the first `setup` (or the first `run`, which chains
`setup`):

```bash
export LOGOS_SCAFFOLD_WALLET_PASSWORD='<your-local-dev-password>'
```

Scaffold hands the value to every wallet and spel subprocess as `LEE_WALLET_PASSWORD`, which
the LEZ wallet reads instead of prompting. Keep it exported for every later command; for a
direct `cargo run --bin run_*`, export `LEE_WALLET_PASSWORD` yourself. A wallet created under
one password cannot be opened with another: re-run with `run --reset` (which wipes the wallet
and re-creates it) after changing it.

`setup` also imports the localnet's **dev funder** account, whose secret key is public (it is
LEZ's own test key, funded by the local network's genesis). It exists only on scaffold's
localnet and test nodes; never send it real funds.

## Repository Hygiene

- Keep `.scaffold/` out of source control.
- Generated projects also ignore `.env.local` by default.
- Treat wallet config and local logs as sensitive development artifacts.

## Network Behavior

Scaffold does not include telemetry.
Network activity is limited to explicit operations you trigger (for example, syncing pinned repositories or calling configured local endpoints).
