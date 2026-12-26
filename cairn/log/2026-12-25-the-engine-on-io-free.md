---
cairn: log
change: the-engine-on-io-free
landed: 2026-12-25
---

# The engine on io-free, the library

Steps 0 to 9 of changes/the-engine-on-io-free: no v1 coroutine is left in the crate. The change stays `active` until neverest, Android and calendula follow (steps 10 to 12). Nothing on disk changes: no format, schema, statement or vector.

## What moved

- The five verbs are plain async functions over io-free (`pimdir_open`, `pimdir_mutate`, `pimdir_upgrade`, `pimdir_rekey`, `pimdir_sync`), asking seven typed requests of two seams (src/coroutine.rs), which `PimdirSourceStore::run` pumps and `serve` answers for the store. A sync lends its report.
- The index's refresh is `pimdir_index_refresh` over eleven requests (src/search/refresh.rs), and the planner's walk one crate-private request (src/search/plan.rs).
- `PimdirCoroutine`, `PimdirCoroutineState`, `PimdirYield`, `PimdirArg` and `PimdirArgError` are gone; a listing no run can act on is a `PimdirListingError`, under the v1 texts. The CLI keeps the code `index-refresh-broken` in its JSON contract, though nothing answers it any more.
- io-free is a dependency of every build; bench/Cargo.toml patches it too.

## Proof

The whole suite was run on v1 and on v2 (scratch copies, never this repository) with every coroutine recording each request, answer and output, under one proptest seed: 1.6 million lines, v1 recorded twice alike. The 529 tests both hold, and the 347 traces of spawned threads and child processes, are identical line for line but for two tests whose own steps changed (below).

## Tests

- Removed, the 18 tests of a broken contract, which io-free refuses itself.
- `coroutines_survive_any_arg_sequence` became `coroutines_survive_any_answer_sequence`: random answers of the kind asked, ill-formed pages and unasked refusals included.
- `an_event_waits_for_the_write_recording_it` reads the lent report after dropping the run at its first write, then runs it again whole.
- `a_meta_fetch_still_sets_the_link_of_an_unlinked_item` lost a stray lookup answer nothing had asked for.
- `a_mutate_failure_says_which_it_is` lost its lines for `PimdirMutateError::Arg`.
- Added: `a_verb_is_send`, `a_refresh_is_send`.

## Left

- Suspected v1 bugs, reproduced: a rekey restarts without bound on `CursorRejected`, even for a listing that sent no cursor; an unasked `NoHead` or `HeadRejected` reads "unexpected arg".
- The API breaks at version 1.0.0, so the CI's semver-checks job fails until the release is 2.0.0.
- The future sizes were not read on arm64.
- bench/ does not compile, nor did it at 1.0.0 (the same four errors): bench/src/main.rs reads `for_source` as infallible.

Capabilities moved: coroutine (the contract), seam, sync, rekey, upgrade, mutate, store and search (the names they ask through).
