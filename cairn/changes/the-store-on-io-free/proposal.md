---
cairn: change
id: the-store-on-io-free
status: active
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

## Scope, ruled by the owner (2026-12-19)

This change only brings the store into Himalaya: the libraries pushed, Himalaya on git pins, coroutine-v2 merged into master. The other applications, the engine on io-free and the reading side on io-free come after, in changes of their own ("Later" below keeps what the surveys found).

## What changes, io-pimdir 1.1.0 (additive)

1. **Feature `pim`** (depends on io-pim): `io_pimdir::pim::PimdirPimConfig`, the io-pim backend moved from Himalaya's src/pimdir/pim.rs:
   - the store reader with the queue overlaid, the short-lived producer per batch, the performer resolution, the store identity, the listings from summaries, the staged writes (flags, copy, move, delete, add, send);
   - errors as io-pim's `PimError` with their codes and the store's messages, no anyhow, no command name of an application;
   - outputs as io-pim's types, Himalaya converting to its own as it does for every binding;
   - the search evaluated on the params' filter (open point 1), no query stashed on the config before the run.
2. **The search hit** (io-pim cairn, search-evaluated-in-the-binding): `io_pimdir::pim::pim_search_hit(filter, raw, flags)`; io-maildir and io-mbox depend on `io-pimdir/pim` + `mail` and evaluate in their coroutine; `PimSearchMatch` leaves io-pim.
3. **io-pim-backends** gains `Backend::Pimdir(PimEndpoint<PimdirPimConfig>)`, feature `pimdir`.
4. **Himalaya** drops `pim_backend!`, `HimalayaBackend`, its aliases, src/pimdir/pim.rs, the `search` module of src/app.rs and `SearchEmailsQuery::matches`; its raw `pimdir` commands keep using io-pimdir's client directly.

The backend still blocks inside its `async fn`, as it does in Himalaya today; io-pim-backends says so (a tokio application runs it with `spawn_blocking`). The CLI keeps sharing the library's version: a minor bump costs it nothing.

## Gates

- io-pimdir: its tests and spec vectors, clippy on every feature set with `pim`.
- io-pim, io-maildir, io-mbox, io-pim-backends: tests, clippy `--all-features`.
- Himalaya: tests, the 18 clippy sets, the local parity (1450 of 1456 today) with its pimdir and Maildir/mbox search cases, the HTTP and Stalwart parities unchanged.

## Open points

1. **The search query.** Closed on 2026-12-19: the pimdir backend searches with the filter's pushdown and evaluates each item with pimdir's mail matcher, which `pim_search_hit` serves on the filter as it serves Maildir and mbox; the query stashed on the config goes and `PimSearch` is unchanged (night.md, ruling 1).
2. **The 517k-store performance gate** (what-the-consumers-need, D7) is not run: no path of the store changes, only who calls it.

## Later, out of this change

What the surveys of 2026-12-19 found, kept for the changes to come:

- The engine is I/O-free on a contract of its own (`PimdirCoroutine`, `PimdirYield` 7 variants, `PimdirArg` 8, the index refresh apart); moving it onto io-free requests at the level of the trade (`PimdirStore`, `PimdirRemote`, `PimdirIndex`) breaks neverest and the Android bridge, its only drivers: io-pimdir 2.0.0.
- `client::{reader, producer, blobs, search}` (about 25k lines) call rusqlite, the filesystem and the locks directly; an I/O-free reading side needs a boundary (the named statement of spec/queries, 247 of them, or reads of the trade), a spike against the 517k store, and the Android SQLite 3.18 floor (AN4).
- The glue cardamum, calendula, unfog and carillon copy (`queue/{show,cancel}.rs` in four of them) moves into the library when they migrate.
- The `pimdir` CLI leaves the crate (a workspace member with its own version, public API only) before the first breaking release.
- journal and alarmd (0.8) and linux-old stay out; a-host-supplies-only-io is closed as superseded when the 2.0.0 change is written.

## Landed, 2026-12-20

The code of "What changes" landed in the night of 2026-12-19 (night.md, journal.md), folded into spec/pim.md and search.md, logged in log/2026-12-20-the-store-on-io-free.md. It differs from the text above in three points: `pim_search_hit` takes a `PimdirMail` the caller builds (`pim_search_hit(filter, &PimdirMail)`), and the feature `pim` needs `mail` alone, no `client`, so io-maildir and io-mbox pull no SQLite; the backend is `io_pimdir::client::pim::PimdirPimConfig` under `all(client, pim)`, no new feature; Himalaya's raw `pimdir` commands run on the backend's session (`PimdirPimSession`) through `PimEndpoint::session_mut()`, keeping only what they alone print. The change stays `active` until its scope is met: the libraries pushed, Himalaya on git pins and coroutine-v2 merged into master, all the owner's.
