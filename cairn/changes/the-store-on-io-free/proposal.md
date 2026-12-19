---
cairn: change
id: the-store-on-io-free
status: draft
created: 2026-12-19
---

# The store on io-free

## Why

The family moved onto io-free (async coroutines taking `Io<V>`, requests grouped by domain, std hosts declared with `app!`) and onto io-pim's endpoints by delegation (io-pim cairn, endpoints-by-delegation, 2026-12-19). io-pimdir did not:

- Its engine is I/O-free but on a contract of its own: `PimdirCoroutine::resume` with `PimdirYield` (7 variants) and `PimdirArg` (8), and the index refresh on another (`PimdirIndexRefreshYield`).
- What the applications use is not I/O-free: `client::{reader, producer, blobs, search}` (about 25k lines) call rusqlite, the filesystem and the locks directly.
- Each interface application re-implements the same glue over it: Himalaya src/pimdir (about 9.7k lines), cardamum (5.7k), calendula (7.8k), unfog (3.1k), carillon (1.1k); `queue/{show,cancel}.rs` is copied in four of them.
- Himalaya's io-pim backend for pimdir (src/pimdir/pim.rs) implements 17 capabilities that ignore `io` and block inside the `async fn`; it lives in Himalaya, so Himalaya needs `pim_backend!` to add it beside io-pim-backends' enum.
- The `pimdir` CLI ships in the same crate (feature `cli`), so any breaking change of the library bumps the CLI.

The owner's rulings of 2026-12-19: the pimdir backend goes into io-pimdir (feature `pim`, the model of the other io-* crates) and into io-pim-backends; io-pimdir 2.0.0 is fine if needed; the library and the CLI must stop sharing a version. The design reached in a-host-supplies-only-io (2026-11-29) holds: two kinds of yield, a leaf of I/O answered by a host and a yield of the trade between two libraries; coroutines kept; the std client behind a feature.

What does not change: the pimdir standard (STORAGE, SYNC, SEARCH), the store on disk, its schema and its statements; a store written by 1.0.0 opens under every version this plan ships.

## The plan, in three phases

### Phase A, io-pimdir 1.1.0 (additive, nothing breaks)

1. **The CLI leaves the crate.** The repository becomes a workspace of two crates with their own versions: io-pimdir (the library) and `pimdir` (the binary, today src/main.rs and src/cli, about 9.3k lines, public API only). build.rs splits with it (the CLI's part and its `#[path]` to src/client/schema/declared.rs, which becomes a public item or a copy checked by a test). tests/cli_*.rs move with the binary.
2. **Feature `pim`** (depends on io-pim): `io_pimdir::pim::PimdirPimConfig`, the io-pim backend moved from Himalaya and made generic:
   - the store reader with the queue overlaid, the short-lived producer per batch, the performer resolution, the store identity, the listings from summaries, the staged writes (flags, copy, move, delete, add, send);
   - errors as io-pim's `PimError` with their codes and the store's messages, no anyhow, no command names of an application;
   - outputs as io-pim's types; the application converts to its own;
   - the per-call state Himalaya stashes on the config goes into the params (see open point 3).
3. **The queue helpers** copied in four applications (show the queue, cancel an entry) become library calls in `client`.
4. **The search hit** (io-pim cairn, search-evaluated-in-the-binding): `io_pimdir::pim::pim_search_hit(filter, raw, flags)`, a `PimSearchFilter` walked over `PimdirMail`, so a Maildir or mbox hit means what pimdir's matcher means. io-maildir and io-mbox depend on `io-pimdir/pim` + `mail` and evaluate in their coroutine; `PimSearchMatch` leaves io-pim.
5. **io-pim-backends** gains `Backend::Pimdir(PimEndpoint<PimdirPimConfig>)`, its feature `pimdir`. Himalaya drops `pim_backend!`, `HimalayaBackend`, its aliases and src/pimdir/pim.rs; cardamum, calendula, unfog and carillon drop their copies of the queue glue.

The backend still blocks inside its `async fn` in this phase: io-pim-backends documents it (a tokio application runs it with `spawn_blocking`).

### Phase B, io-pimdir 2.0.0: the engine on io-free

1. **The two seams become io-free requests**, at the level of the trade, not of SQL (Android answers them with its own store):
   - group `PimdirStore`: `Load`, `LookupObject`, `Write`, `Verify`;
   - group `PimdirRemote`: `Enumerate`, `Fetch`, `Push` (the blocking trait `PimdirRemote` goes);
   - the index refresh's yields as a third group, `PimdirIndex`.
2. **The verbs become `async fn`**: open, upgrade, mutate, sync, rekey, index refresh. `PimdirCoroutine`, `PimdirYield`, `PimdirArg` and `PimdirArgError` go.
3. **The std store becomes a host module** (feature `client`): `io_pimdir::client::host`, answering `PimdirStore` and `PimdirIndex` with rusqlite, holding the owner lock and the connections for the `App`'s life.
4. **Consumers**: neverest answers `PimdirRemote` with a host composing io-pim capabilities (its `PimRemote` bridge, `CachedFetchRemote`, the Graph remote become serves); the Android bridge drives the verbs through its catalogue and answers `PimdirStore` over its JSON wire as today.

### Phase C, io-pimdir 2.0.0: the reading and writing side on io-free

1. **Reader, producer and search become coroutines** yielding store reads and enqueues, answered by the same host module. The boundary is the named statement of spec/queries (247 statements, already generated into `sql::*`) with its params, giving rows; a transaction is one request carrying its statements, so no lock or transaction spans two yields; the dynamic search SQL (client/search/compile.rs) travels as text; blobs yield io-fs requests in the order they keep today (bodies written and synced before the transaction opens).
2. **The pim backend becomes I/O-free**: its capabilities yield, its bounds name the groups; the `spawn_blocking` note goes.
3. **The applications** keep their reads through the backend or the coroutines, on their `app!` catalogue with one more line (`pimdir: io_pimdir::client::host`).

B and C ship together as 2.0.0, so the family takes one major; A ships first and alone.

## Gates

- Every phase: io-pimdir's tests, its spec vectors, clippy on every feature set; the 517k-store performance gate of what-the-consumers-need (D7: no path more than 3% slower), on the no-op sync, `list_summaries` and the search.
- A: Himalaya's local parity (1450 of 1456 today) with its pimdir and Maildir/mbox search cases; cardamum, calendula, unfog and carillon tests.
- B: neverest's sync suites against its test servers; the Android bridge's tests.
- C: the same, plus a 1.0.0 store opened, read and synced by 2.0.0.

## Open points

1. **Where the CLI goes.** A workspace member in this repository (proposed: one repository, two versions), its own repository like the other CLIs, or the specification's repository (pimalaya/pimdir, not a crate today). The crate name `pimdir` on crates.io is to check.
2. **The store boundary in phase C.** The named statement (proposed) or reads at the level of the trade (list summaries, read an item). Statements keep one host for every application but make the search pay a yield per statement; the Android SQLite 3.18 floor rewrites 36 statements (AN4), which the statement boundary has to carry. A spike on `list_summaries` and one search against the 517k store decides before C starts.
3. **The search query in the pim backend.** pimdir searches its own index with the whole SEARCH §8 query, richer than `PimSearchFilter`; Himalaya stashes the parsed query on the config today. Proposed: io-pim's `PimSearch` carries the query text too (`text: Option<&str>`, the family's one search language), which pimdir parses and the other backends ignore.
4. **The prepared-statement cache** (rusqlite `cache`) moves into the host, keyed by statement name.
5. **mmap of `index.hits`** stays inside the host (a host may map a file), not a request.
6. **journal and alarmd** (io-pimdir 0.8) and linux-old stay out; linux (a 50-line stub) follows C.
7. **a-host-supplies-only-io**: this plan carries its design reached and its rulings; it is closed as superseded when this one is ruled.
