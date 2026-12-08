# soroban-sim-component

WASI Preview 2 component interface to Soroban Sim, including simulation and
network-session resources. Build with:

```sh
cargo build -p soroban-sim-component --target wasm32-wasip2 --release
```

Besides simulation and network sessions, it exports `check-authorization`:
one contract call run with its signed authorization entries in enforcing mode,
answering accepted, refused or needs-state. Accepted means every supplied entry
was consumed by a `require_auth` and verified; an entry not matched to an
authorization the call requires is refused as `unused-authorization-entry` (see the
[architecture notes](https://github.com/theahaco/soroban-sim/blob/main/docs/architecture.md#the-typed-enforcing-check)).

This crate links the protocol-29 host. `soroban-sim-component-p30` is the same
component built against the protocol-30 host; load the one that matches the
network's protocol.

The package includes its WIT interface. The component deliberately uses the
smaller recording-mode host for application; the native CLI uses exact-apply.
Use Jco to transpile the component for a browser host.

See the [browser session guide](https://github.com/theahaco/soroban-sim/blob/main/docs/browser-session.md).
