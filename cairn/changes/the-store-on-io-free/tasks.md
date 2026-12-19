---
cairn: tasks
change: the-store-on-io-free
---

- [ ] Owner answers on the open points

## Phase A, io-pimdir 1.1.0

- [ ] Workspace: the `pimdir` binary in its own crate, build.rs and tests/cli_*.rs with it
- [ ] Feature `pim`: `PimdirPimConfig` moved from Himalaya, generic, io-pim errors and outputs
- [ ] Queue show and cancel as library calls
- [ ] `pim_search_hit` under `pim`; io-maildir and io-mbox evaluate in their coroutine; `PimSearchMatch` removed from io-pim
- [ ] io-pim-backends: `Backend::Pimdir`
- [ ] Himalaya: `pim_backend!`, `HimalayaBackend` and src/pimdir/pim.rs removed; local parity
- [ ] cardamum, calendula, unfog, carillon: queue glue removed
- [ ] Specs folded, logs written in every repository touched

## Phase B, io-pimdir 2.0.0

- [ ] Requests `PimdirStore`, `PimdirRemote`, `PimdirIndex`
- [ ] Verbs as `async fn`; the old contract removed
- [ ] `client::host` module answering the store and the index
- [ ] neverest: remotes as serves; sync suites
- [ ] Android bridge: verbs on its catalogue; its tests

## Phase C, io-pimdir 2.0.0

- [ ] Spike: the store boundary on `list_summaries` and one search, 517k store
- [ ] Reader, producer and search as coroutines; blobs on io-fs
- [ ] The pim backend I/O-free
- [ ] Applications on the host module; performance gate; a 1.0.0 store under 2.0.0
- [ ] Specs folded, logs, a-host-supplies-only-io closed
