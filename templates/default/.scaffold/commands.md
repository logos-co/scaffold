# Command References

- localnet (standalone LEZ sequencer, home in `.scaffold/localnet/home`): `logos-scaffold localnet start|status|logs|stop`
- sequencer by hand: `<lez>/target/release/sequencer_service start .scaffold/localnet/home --rpc-listen-address 127.0.0.1:3040`
- wallet commands: `logos-scaffold wallet -- <args>`
- deployed program addresses: `.scaffold/state/deployments.json`
- localnet json status: `logos-scaffold localnet status --json`
- doctor json status: `logos-scaffold doctor --json`
- diagnostics bundle for issue reports: `logos-scaffold report --tail 500`
