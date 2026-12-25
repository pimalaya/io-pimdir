---
cairn: tasks
change: the-engine-on-io-free
---

- [x] Open decisions 1 to 5 of proposal.md: the five recommendations accepted (2026-12-25)
- [x] 0. io-free a plain dependency; the seven requests, two groups, `PimdirEngine` and the two bounds in src/coroutine.rs; `serve` and `pump` in src/client/run.rs beside the v1 runner
- [x] 1. `pimdir_open`; the `Send` assertion and the stepping helper of the inline tests
- [x] 2. `pimdir_mutate`; `PimdirSourceStore::mutate` over `PimdirStoreSeam`; the producer's pump with its first-load flag; tests/roundtrip.rs
- [x] 3. `pimdir_upgrade`
- [x] 4. `pimdir_rekey`; tests/engine/rekey_cases.rs, tests/engine/rekey_scale.rs
- [x] 5. `pimdir_sync` with the lent report; `prepare_sync` answers params; tests/vectors_sync.rs, tests/settled_collections.rs, tests/engine/chunked_pushes.rs
- [x] 6. `PimdirCoroutine`, `PimdirYield`, `PimdirArg`, `PimdirArgError`, `service` and the v1 `run` deleted, `pump` renamed `run`; the 17 contract tests removed; the fuzz of tests/engine/property.rs over well-typed answers
- [x] 7. The eleven index requests and `pimdir_index_refresh`; src/client/search/refresh.rs and the loop of `PimdirIndex::refresh`; tests/search.rs, tests/search_pure.rs; `a_broken_contract_is_refused` removed
- [x] 8. The walk over `PimdirWalkRead`; `PimdirCoroutineState` deleted
- [x] Gates: tests on every feature set of the CI, `cli` included, the no_std core, clippy, rustdoc; spec vectors; no v1 name left in src, tests or bench
- [x] 9. delta.md folded into the spec, the names in passing of the other requirements updated, CHANGELOG.md, a log entry; the io-free patch in bench/Cargo.toml
- [ ] a-host-supplies-only-io closed as superseded
- [x] calendula: the fixture of src/pimdir/client.rs:869 calls `write` (can land first)
- [x] io-pimdir coroutine-v2 pushed (owner)
- [x] 10. neverest on the branch: `[patch.crates-io]` for io-pimdir, src/sync/mod.rs, driver/reconcile.rs, driver/hydrate.rs, the test of src/msgraph/client/mail.rs
- [x] 11. Android on the branch: rust/src/offline.rs, rust/src/search/refresh.rs, rust/src/ffi/vector.rs; the sync vectors through the Java store
- [ ] Android: future sizes read on arm64
- [x] 12. Every other root linking io-pimdir patched to the same branch and relocked
- [ ] After the merge, before 2.0.0: the CLI out of the crate, the migration guide, the suspected bugs, the version
