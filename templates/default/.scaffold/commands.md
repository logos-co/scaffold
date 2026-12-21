# Command References

- localnet (standalone LEZ sequencer, home in `.scaffold/localnet/home`): `lgs localnet start|status|logs|stop`
- sequencer by hand: `<lez>/target/release/sequencer_service start .scaffold/localnet/home --rpc-listen-address 127.0.0.1:3040`
- wallet commands: `lgs wallet -- <args>`
- deployed program addresses: `.scaffold/state/deployments.json`
- localnet json status: `lgs localnet status --json`
- doctor json status: `lgs doctor --json`
- diagnostics bundle for issue reports: `lgs report --tail 500`
