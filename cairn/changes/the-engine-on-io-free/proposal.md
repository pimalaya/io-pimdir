---
cairn: change
id: the-engine-on-io-free
status: active
created: 2026-12-25
---

# The engine on io-free

## Why

The family moved to io-free: a coroutine is a plain `async fn` asking requests. io-pimdir still has three contracts of its own:

- the verbs: `PimdirCoroutine`, `PimdirCoroutineState`, `PimdirYield` (7 variants), `PimdirArg` (8), `PimdirArgError` (src/coroutine.rs), implemented by src/open.rs, mutate.rs, upgrade.rs, rekey.rs and sync.rs;
- the index refresh: `PimdirIndexRefreshYield` (11) and `PimdirIndexRefreshArg` (10), src/search/refresh.rs;
- the search walk: `PimdirWalk`, crate-private, src/search/plan.rs:1081, an inherent `resume` returning `PimdirCoroutineState`.

The owner's goal (2026-12-25): no v1 coroutine left before the `coroutine-v2` branches merge. This is the engine half of what the-store-on-io-free kept under "Later", and what a-host-supplies-only-io designed first; that change closes as superseded once this one is accepted.

## What does not change

The pimdir standard, the store on disk, its schema and its statements. A store written by 1.0.0 opens unchanged. Every verb asks the same things in the same order with the same contents, and writes the same batches. Known oddities are kept (last section).

## Where the line falls

Moves: the five verbs, the index refresh, the walk, and the loops driving them: src/client/run.rs, src/client/producer.rs:2255-2310, src/client/search.rs:966-985 and 1911-1966, and the `answer` match of src/client/search/refresh.rs.

Stays blocking over rusqlite: `PimdirSourceStore::{load, lookup_objects, verify, write}` and all of `client::{reader, producer, blobs, search, write, lock}`. They answer a request as they answered a yield. The backend `client::pim`, which blocks inside its `async fn`, is untouched. An I/O-free reading side is another change, with its own spike.

## The requests

One per yield of today, at the level of the trade. The verbs' requests live in src/coroutine.rs, as io-maildir keeps its bound there, and `PimdirWritten` stays at its path. No request streams, so every output is owned and a host pumps with `ReadBufferNone`.

```rust
pub enum PimdirStoreSlot {}
pub enum PimdirRemoteSlot {}

pub struct PimdirCollectionLoadParams { pub collection: PimdirCollectionId, pub selection: PimdirLoadSelection }
pub struct PimdirCollectionEnumerateParams { pub collection: PimdirCollectionId, pub request: PimdirEnumerate }
pub struct PimdirItemFetchParams { pub collection: PimdirCollectionId, pub handles: Vec<PimdirHandle>, pub tier: PimdirTier }
pub struct PimdirChangePushParams { pub collection: PimdirCollectionId, pub changes: Vec<PimdirChange> }

impl Request for PimdirCollectionLoad { type Params = PimdirCollectionLoadParams; type Output<'a> = PimdirLoaded; }
impl Request for PimdirObjectLookup { type Params = Vec<PimdirLinkId>; type Output<'a> = BTreeMap<PimdirLinkId, Vec<PimdirHeldObject>>; }
impl Request for PimdirBodyVerify { type Params = Vec<PimdirHash>; type Output<'a> = BTreeSet<PimdirHash>; }
impl Request for PimdirBatchWrite { type Params = Vec<PimdirWriteOp>; type Output<'a> = PimdirWritten; }

impl Request for PimdirCollectionEnumerate { type Params = PimdirCollectionEnumerateParams; type Output<'a> = PimdirEnumerated; }
impl Request for PimdirItemFetch { type Params = PimdirItemFetchParams; type Output<'a> = Vec<PimdirFetchedItem>; }
impl Request for PimdirChangePush { type Params = PimdirChangePushParams; type Output<'a> = Vec<PimdirPushResult>; }
```

Each is a `pub enum Name {}`. The first four route to `PimdirStoreSlot`, the last three to `PimdirRemoteSlot`. The seams are separable at three levels:

```rust
pub trait PimdirStoreIo: Yields<PimdirCollectionLoad> + Yields<PimdirObjectLookup> + Yields<PimdirBodyVerify> + Yields<PimdirBatchWrite> {}
pub trait PimdirRemoteIo: Yields<PimdirCollectionEnumerate> + Yields<PimdirItemFetch> + Yields<PimdirChangePush> {}

vocab! { PimdirStoreSeam, PimdirStoreYield, PimdirStoreOutput {
    Load(PimdirCollectionLoad), Lookup(PimdirObjectLookup), Verify(PimdirBodyVerify), Write(PimdirBatchWrite),
} }
vocab! { PimdirRemoteSeam, PimdirRemoteYield, PimdirRemoteOutput {
    Enumerate(PimdirCollectionEnumerate), Fetch(PimdirItemFetch), Push(PimdirChangePush),
} }
vocab! { PimdirEngine, PimdirEngineYield, PimdirEngineOutput {
    Store(group crate::pimdir_store_group), Remote(group crate::pimdir_remote_group),
} }
```

Both traits have a blanket implementation. The two group macros are exported, so an application can embed one seam in its own catalogue and serve the other by hand. `PimdirArg::Write` (a write recording nothing beyond its ops) becomes `PimdirWritten::default()`.

The index requests stay in src/search/refresh.rs, slot `PimdirIndexSlot`, vocabulary `PimdirIndexSeam` with `PimdirIndexYield` and `PimdirIndexOutput`, bound `PimdirIndexIo`:

| Request | Params | Output |
| --- | --- | --- |
| `PimdirIndexMetaRead` | `()` | `PimdirIndexMeta` |
| `PimdirIndexReexpandRead` | `PimdirIndexReexpandParams { old: PimdirIndexHorizon, new: PimdirIndexHorizon, tzdb_version: String, floating_zone: String }` | `Vec<PimdirIndexKey>` |
| `PimdirIndexMissingRead` | `()` | `Vec<PimdirIndexFeedRow>` |
| `PimdirIndexFeedRead` | `PimdirIndexFeedParams { since: i64, limit: usize }` | `Vec<PimdirIndexFeedRow>` |
| `PimdirIndexHeldRead` | `PimdirIndexHeldParams { placements: Vec<PimdirIndexKey>, objects: Vec<PimdirHash> }` | `PimdirIndexHeld { placements: Vec<PimdirIndexPlacement>, objects: BTreeSet<PimdirHash> }` |
| `PimdirIndexBodyRead` | `Vec<PimdirHash>` (at most `BODIES_MAX`) | `BTreeMap<PimdirHash, Vec<u8>>` |
| `PimdirIndexSummaryRead` | `Vec<PimdirIndexKey>` | `BTreeMap<PimdirIndexKey, PimdirIndexSummary>` |
| `PimdirIndexMessageRead` | `Vec<String>` | `BTreeMap<String, PimdirIndexMessage>` |
| `PimdirIndexThreadRead` | `Vec<String>` | `Vec<PimdirIndexThreadRow>` |
| `PimdirIndexGoneRead` | `()` | `PimdirIndexGone` |
| `PimdirIndexWrite` | `Vec<PimdirIndexOp>` | `()` |

The walk asks one crate-private request, `PimdirWalkRead` (`PimdirWalkStep` to `Vec<PimdirWalkRow>`), which is its own vocabulary and needs no `vocab!`.

## The coroutines

```rust
pub async fn pimdir_open<V: PimdirStoreIo>(io: Io<V>, collection: PimdirCollectionId) -> PimdirLoaded;
pub async fn pimdir_mutate<V: PimdirStoreIo>(io: Io<V>, params: PimdirMutateParams) -> Result<PimdirMutateReport, PimdirMutateError>;
pub async fn pimdir_upgrade<V: PimdirStoreIo + PimdirRemoteIo>(io: Io<V>, params: PimdirUpgradeParams) -> PimdirUpgradeReport;
pub async fn pimdir_rekey<V: PimdirStoreIo + PimdirRemoteIo>(io: Io<V>, collection: PimdirCollectionId, accept_absences: bool) -> Result<PimdirRekeyReport, PimdirListingError>;
pub async fn pimdir_sync<V: PimdirStoreIo + PimdirRemoteIo>(io: Io<V>, params: PimdirSyncParams, report: &mut PimdirSyncReport) -> Result<(), PimdirListingError>;
pub async fn pimdir_index_refresh<V: PimdirIndexIo>(io: Io<V>, params: PimdirIndexRefreshParams) -> PimdirIndexRefreshOutput;

pub struct PimdirMutateParams { pub collection: PimdirCollectionId, pub mutation: PimdirMutation, pub syncs_target: bool, pub target_synced: bool }
pub struct PimdirUpgradeParams { pub collection: PimdirCollectionId, pub handles: Vec<PimdirHandle>, pub tier: PimdirTier, pub options: PimdirUpgradeOptions }
pub struct PimdirSyncParams { pub collection: PimdirCollectionId, pub options: PimdirSyncOptions, pub beside_others: bool, pub scope_bound: bool, pub heads: PimdirHeads }
pub struct PimdirIndexRefreshParams { pub now: i64, pub batch: usize, pub floating_zone: String, pub missing: bool }

pub enum PimdirListingError { Unexpected, Unresumable, Incomplete }
```

Each params struct has a `new` giving the defaults of the v1 builders (`syncs_target` false, `target_synced` true, `beside_others` false, `scope_bound` true, no heads, zone `UTC`, `missing` true).

- **Open and mutate ask the store alone.** The bound says so, so `PimdirOffline` goes, and with a total `serve` the five `unreachable!` of src/client/run.rs.
- **The report of a sync is lent.** neverest reads it after a pause (src/sync/driver/reconcile.rs:146) and the Android vector runner after a failure (rust/src/ffi/vector.rs:75-76), both once the coroutine stopped. The engine resets it on its first poll and moves an event in only once its write is answered, as today; a caller reads it when the future is dropped.
- **Errors.** A wrong or missing answer panics in io-free ("Misuse panics, never corrupts"), so `MissingArg` and the driver's half of `UnexpectedArg` go. What a connector can still cause stays an error, under the same text: `UnresumablePage`, `IncompleteListing`, and `UnexpectedArg` for a `NoHead`, `HeadRejected` or `CursorRejected` nothing asked for (src/sync.rs:704 and 2855, src/rekey.rs:887).
- **State.** The verb structs stay as private state with their methods. Only `resume`, `State` and the functions returning a `PimdirCoroutineState` are rewritten, as loops: the v1 step functions call each other in a ring (`step`, `landed`, `enumerate`, `take_page`, `merge_step`; and twelve functions of the refresh), which an `async fn` cannot do without boxing.
- **`PimdirSync::PUSH_CHUNK` and `WRITE_CHUNK`** become `PIMDIR_SYNC_PUSH_CHUNK` and `PIMDIR_SYNC_WRITE_CHUNK`.

## The host's failures

A store or remote failure never enters the engine today: the runner drops the coroutine and returns its own error. That stays. Outputs are plain values, a host drives a `Pump` by hand and leaves the loop on failure, keeping its error type (`PimdirError`, anyhow, `BridgeError` with its HTTP status). The cost: an `app!` module must answer every request and cannot abort, so it cannot serve these seams as they stand. No application wants it today (open decision 1).

## The drivers

### io-pimdir

`PimdirSourceStore::service` becomes `serve`, total, so nothing is handed back; `run` takes the engine as a closure, which ties the vocabulary at compile time:

```rust
pub fn serve(&mut self, ask: PimdirStoreYield) -> Result<PimdirStoreOutput<'static>, PimdirError>;
pub fn run<F, Fut, T, E, R>(&mut self, engine: F, remote: &mut R) -> Result<T, PimdirRunError<R::Error, E>>
where F: FnOnce(Io<PimdirEngine>) -> Fut, Fut: Future<Output = Result<T, E>>, R: PimdirRemote;
```

`open_collection`, `upgrade`, `mutate`, `sync` and `rekey` keep their arguments; the coroutine error of the first two becomes `Infallible`, that of the last two `PimdirListingError`. `prepare_sync` answers `PimdirSyncParams`. The producer pumps `pimdir_mutate` over `PimdirStoreSeam`, takes the ops of the write request and drops the pump unanswered, as it drops the coroutine today. `PimdirIndex::refresh` pumps over `PimdirIndexSeam` inside its transaction.

### neverest, src/sync/mod.rs

Sketches: the mapping of errors and the other arms are left out.

Before:

```rust
let yielded = match coroutine.resume(arg.take()) {
    PimdirCoroutineState::Complete(Ok(out)) => return Ok(Paged::Done(out)),
    PimdirCoroutineState::Complete(Err(err)) => return Err(anyhow!("Offline engine error: {err}")),
    PimdirCoroutineState::Yielded(yielded) => yielded,
};
arg = Some(match store.service(yielded)? {
    Ok(arg) => arg,
    Err(PimdirYield::WantsEnumerate { collection, request }) => {
        if pager.at_rest(store, &collection, landed, resumed, next) == Rest::Pause {
            return Ok(Paged::Paused(coroutine));
        }
        PimdirArg::Enumerate(remote.enumerate(&collection, request)?)
    }
```

After:

```rust
let engine = pin!(engine(Io::new()));
let mut pump = Pump::<PimdirEngine, _, _>::new(engine, ReadBufferNone::default());
loop {
    let (request, answer) = match pump.resume() {
        PumpState::Complete(Ok(out)) => return Ok(Paged::Done(out)),
        PumpState::Complete(Err(err)) => return Err(anyhow!("Offline engine error: {err}")),
        PumpState::Yielded { request, answer } => (request, answer),
    };
    answer.reply(match request {
        PimdirEngineYield::Store(ask) => PimdirEngineOutput::Store(store.serve(ask)?),
        PimdirEngineYield::Remote(PimdirRemoteYield::Enumerate(ask)) => {
            if pager.at_rest(store, &ask.collection, landed, resumed, next) == Rest::Pause {
                return Ok(Paged::Paused);
            }
            let listed = remote.enumerate(&ask.collection, ask.request)?;
            PimdirEngineOutput::Remote(PimdirRemoteOutput::Enumerate(listed))
        }
```

`Paged::Paused` carries nothing: `sync_side` owns the report and lends it. The pager still writes through the same store between two requests, the pump borrowing the engine alone. The error texts stay. reconcile.rs and hydrate.rs change only where they build a verb and where the pause is read; `PimRemote`, `CachedFetchRemote` and the 8 test connectors do not move, `PimdirRemote` staying (open decision 2).

### Android, rust/src/offline.rs

Before:

```rust
pub fn drive<C, R>(&mut self, coroutine: &mut C) -> Result<R, BridgeError>
where C: PimdirCoroutine<Yield = PimdirYield, Return = R> {
    let yielded = self.dated.strip(yielded);
    let reply = self.host.serve(&yield_json(&yielded, self.loaded.as_deref()))?;
    let parsed = parse_arg(&yielded, &reply)?;
    self.dated.record(&parsed);
    arg = Some(parsed);
```

After:

```rust
pub fn drive<F, Fut>(&mut self, engine: F) -> Result<Fut::Output, BridgeError>
where F: FnOnce(Io<PimdirEngine>) -> Fut, Fut: Future {
    let request = self.dated.strip(request);
    let reply = self.host.serve(&request_json(&request, self.loaded.as_deref()))?;
    let output = parse_output(&request, &reply)?;
    self.dated.record(&output);
    answer.reply(output);
```

The JSON between Rust and Java does not change, so no Java changes. `OfflineSync::coroutine`, `upgrading` and `mutating` answer params. rust/src/ffi/vector.rs lends a report and reads it on its three outcomes. rust/src/search/refresh.rs replaces its loop (lines 85-97) and the names of its 11 arms.

### Others

- calendula, src/pimdir/client.rs:869: the test fixture calls `service(WantsWrite(..))`; `PimdirSourceStore::write(..)` does the same and exists in 1.0.0, so it can land before anything here.
- io-pim-account, src/pimdir.rs: already an io-free request of its own, no v1 name. Nothing to do.
- himalaya, cardamum, carillon, linux, unfog, io-maildir, io-mbox, io-pim-backends: no engine name used, a relock only.
- cairn/changes/a-decryption-break plans a break through `PimdirIndexRefreshYield`: it becomes a twelfth index request.

## What an async fn could have made harder

| Relied on today | Finding |
| --- | --- |
| State read between resumes | Only `report()`, and only after the run stopped: lent |
| Dropped midway | The producer at its write, neverest's pause, any host failure. A pump drops anywhere, no engine future owns a resource |
| Restarted | Nobody restarts a coroutine; every run builds one |
| Several engines at once | neverest's workers each build, drive and drop an engine in one thread on their own store. No sharing |
| `Send` | Both spiked futures are `Send`; a compile-time assertion per verb keeps it |
| Borrowed args | Only the report. `Request` params are `'static`, and every yield is owned already |
| no_std | io-free is no_std; the verbs need alloc alone, as today |
| Stack | See the spike: under 3 KiB for the sync, its v1 struct being 2,224 bytes already |
| Bodies | Same `PimdirFetchedBody`: a body staged by the connector goes by its object, never through the engine |

## The spike

Run on 2026-12-25 on a scratch copy of the crate (never in this repository): the seven requests with their groups, `pimdir_sync` and `pimdir_rekey` ported over the existing private methods, `PimdirSourceStore::{sync, rekey}` pumping them.

- All tests pass with features `search,indexer`: 92 test binaries, 1,183 passed, 0 failed, 8 ignored. The CLI tests were not built.
- The sync vectors, their loop moved onto the port, all reproduce (tests/vectors_sync.rs).
- The sync future is 640 bytes beside its 2,224 bytes of state, the rekey 1,016 with its 224 (x86-64, debug build).
- A lent report read after a dropped engine, a closure lending it, and an offline verb stepped by `Driver` over `PimdirStoreSeam` all compile and pass.

Open, mutate, upgrade, the refresh and the walk were not ported. Nothing was built for Android.

## Steps

Each step compiles and passes its tests: v1 and v2 live side by side until step 6, the second runner being named `pump` until it takes the name `run`. Counts are lines of the file today, production / inline tests; most of a file does not move, the state machine being the part rewritten.

| Step | Files | Production | Tests |
| --- | --- | --- | --- |
| 0. io-free mandatory, the seven requests, `serve` and a second runner | src/coroutine.rs, src/client/run.rs | 213, 348 | 19, 0 |
| 1. Open | src/open.rs | 70 | 107 |
| 2. Mutate, `run.rs::mutate`, the producer | src/mutate.rs, src/client/producer.rs (56 lines of 2,451), tests/roundtrip.rs | 1,180 | 1,618, 1,148 |
| 3. Upgrade | src/upgrade.rs | 907 | 1,245 |
| 4. Rekey | src/rekey.rs, tests/engine/rekey_cases.rs, tests/engine/rekey_scale.rs | 910 | 1,070, 1,113, 96 |
| 5. Sync | src/sync.rs, tests/vectors_sync.rs, tests/settled_collections.rs, tests/engine/chunked_pushes.rs | 3,099 | 3,578, 1,735, 517, 79 |
| 6. The verbs' v1 contract deleted | src/coroutine.rs, src/client/run.rs, tests/engine/property.rs | as step 0 | 1,659 |
| 7. Index refresh | src/search/refresh.rs, src/client/search/refresh.rs, src/client/search.rs:966-985, tests/search.rs, tests/search_pure.rs | 1,665, 667 | 94, 4,884, 334 |
| 8. Walk, then `PimdirCoroutineState` deleted | src/search/plan.rs:1081-1285, src/client/search.rs:1911-1966 | 1,363 | 396 |
| 9. Spec, log, changelog, README | | | |
| 10. neverest | src/sync/mod.rs, driver/reconcile.rs, driver/hydrate.rs, msgraph/client/mail.rs (test) | 245, 717, 670 | 0, 84, 166, 1,510 |
| 11. Android | rust/src/offline.rs, rust/src/search/refresh.rs, rust/src/ffi/vector.rs | 602, 835, 351 | 507, 0, 0 |
| 12. calendula's fixture, relocks | src/pimdir/client.rs:869 | | |

The five verbs total 6,166 production lines and 7,618 inline test lines. Steps 1 to 5 are independent of each other: `PimdirSync::land` (src/sync.rs:1409), which rekey calls, stays on the private state struct. Sync comes last as the largest.

**Tests.** `Driver::resume` has the shape of the v1 `resume`, so a stepping test changes names, not meaning. The generated sums derive no `Debug`, so the `panic!("got {state:?}")` arms need a helper naming the variant. The 18 inline tests of a broken contract go, their case being io-free's to test: `missing_arg_errors`, `unexpected_arg_errors` and `a_completed_*_does_not_resume` in mutate, upgrade, rekey and sync (12), four in open.rs, `a_broken_contract_is_refused` in refresh.rs, `the_two_contract_breaks_read_apart` in coroutine.rs. `a_mutate_failure_says_which_it_is` loses its `Arg` line. The fuzz of tests/engine/property.rs:115 feeds random args; it becomes random well-typed answers, so it still proves no verb panics on what a host may say; each of steps 1 to 5 moves its verb there.

## Public names that go

- src/coroutine.rs: `PimdirCoroutine`, `PimdirCoroutineState`, `PimdirYield`, `PimdirArg`, `PimdirArgError` (now `PimdirListingError`).
- The verb structs and their builders: `PimdirOpen`, `PimdirMutate`, `PimdirUpgrade`, `PimdirRekey`, `PimdirSync` (with `report()` and its two constants).
- `PimdirIndexRefresh`, `PimdirIndexRefreshYield`, `PimdirIndexRefreshArg`.
- `PimdirMutateError::Arg` (code `coroutine-arg`), `PimdirError::Refresh` (code `index-refresh-broken`).
- `PimdirSourceStore::service`; `run`, `prepare_sync` and the error types of the five verb methods change.

This breaks the API: the release is 2.0.0, with a migration guide, and per the-store-on-io-free the `pimdir` CLI leaves the crate before it. Neither blocks the merge. The branch keeps version 1.0.0 until then, because `[patch.crates-io]` only replaces a version the dependents accept.

## Risks

- **Two io-pimdir in one graph.** neverest, Android, linux and unfog take 1.0.0 from crates.io with no patch entry; the others patch the `master` branch. Every root linking the store must patch the same `coroutine-v2` branch, or two copies of its types meet. The push is the owner's, and steps 10 to 12 wait for it.
- **A completed error could be resumed.** The 11 failures of src/mutate.rs:920-1075 and src/sync.rs:704 complete without reaching `Done`, against "A completed coroutine does not resume". No driver does it; v2 closes it.
- **The producer's first load.** src/client/producer.rs:2264 answers the first load with the whole hub projection, ignoring its selection, and only that one carries `conflicted` (2291 does not). The pump needs a first-load flag; losing it changes which edits park.
- **Empty writes.** A sync skips an empty final write (src/sync.rs:1510-1522) but not the write after a push chunk; an upgrade writes even an empty batch after a fetch. Both are visible to a host counting transactions.
- **Order in the refresh.** `ask` (src/search/refresh.rs:309) writes the pending ops before any read, and every later read relies on it. It is the largest state machine (13 waiting states) and the spike did not cover it: port it with tests/search.rs `memory::a_consumer_of_its_own_shape_folds_the_canonical_index` as the gate.
- **io-free becomes mandatory** for every build of the crate, so 2.0.0 cannot publish before io-free does.

Suspected bugs, reproduced and not fixed here, for the block after the merge:

- A rekey restarts on every `CursorRejected`, even for a listing that sent no cursor, without bound (src/rekey.rs:758); a sync refuses that case (src/sync.rs:704).
- An unasked `NoHead` or `HeadRejected` reads "unexpected arg", which names the driver for the connector's fault.

## Open decisions

1. **Plain outputs or `Result`.** With `Result` outputs an `app!` module could serve a seam, at the price of a shared error type erasing neverest's and Android's, and of a failure path through every verb. Recommended: plain. Changing it later breaks the API again, so it is worth settling before 2.0.0.
2. **`PimdirRemote`.** It is the connector side of the blocking runner, not a strategy given to the engine, and 2 production connectors of neverest, neverest-sandbox and 22 test ones (14 here, 8 in neverest) implement it. Recommended: keep it in this change.
3. **The CLI code `index-refresh-broken`** is in the JSON contract (tests/json_contract/pimdir-error.schema.json:238) and can no longer happen. Recommended: drop it from the library, keep it in the CLI's schema until the CLI's own next major.
4. **The error's name and text.** Recommended: `PimdirListingError` with the v1 texts, neverest printing them; rewording goes with the suspected bugs.
5. **Inline tests.** The family puts public-API tests in tests/. Recommended: port the 7,618 lines in place, so the diff shows their meaning kept, and move them in a change of their own.
