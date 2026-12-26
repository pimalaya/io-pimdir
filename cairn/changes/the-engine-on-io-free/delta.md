---
cairn: delta
change: the-engine-on-io-free
---

## ADDED Requirements

### Requirement: The store and the remote are two seams
The engine SHALL ask the store through `PimdirCollectionLoad`, `PimdirObjectLookup`, `PimdirBodyVerify` and `PimdirBatchWrite`, and the remote through `PimdirCollectionEnumerate`, `PimdirItemFetch` and `PimdirChangePush`, each group with its slot, its bound (`PimdirStoreIo`, `PimdirRemoteIo`) and its vocabulary, so a host serves one and leaves the other to someone else. `pimdir_open` and `pimdir_mutate` SHALL be bound by the store alone.

### Requirement: A host failure ends the run outside the engine
An output SHALL carry no failure of the host: a host that cannot answer drops the engine and returns its own error. What landed stays, and nothing is written on the way out.

#### Scenario: The remote fails on a second page
- GIVEN a sync whose first page landed
- WHEN the remote fails the next listing and the host drops the engine
- THEN the lent report holds what the first page did, and the round stays open at its cursor

### Requirement: The report of a sync is lent
`pimdir_sync` SHALL write its report in the `PimdirSyncReport` its caller lends, reset when the run starts, so a run paused or failed midway leaves there what its landed pages did (pimdir SYNC §5).

## MODIFIED Requirements

### Requirement: An offline read is a verb
Reading a collection without a remote SHALL go through the same requests as everything else (`pimdir_open`), rather than through a direct storage call. A consumer holding the engine holds one way to reach a replica, so a projection built offline and one built during a sync cannot drift apart, and a storage implements one seam rather than a seam plus a back door.

`pimdir_open` SHALL scope its load to the whole collection: it is one of the two verbs that reason about what is *missing* from a replica rather than about named rows, its answer being the projection itself.

### Requirement: The index refreshes without I/O
The first paragraph becomes as follows, the others keeping their text under the new names (`PimdirIndexWrite` for `Writes`, `PimdirIndexFeedRead` for `WantsFeed`, `PimdirIndexMissingRead` for `WantsMissing`, `PimdirIndexGoneRead` for `WantsGone`):

The crate SHALL offer the index's refresh as a coroutine, `search::refresh::pimdir_index_refresh(io, params)`, folding one batch of the feed per run (SEARCH §4) and asking typed reads and typed writes, never SQL, so an owner holding its own SQLite indexes without the crate opening a file. Its params state `now`, `batch`, the floating zone (`UTC` by default) and whether the run begins a pass and so first folds the placements recorded missing (true by default). Its reads are `PimdirIndexMetaRead`, `PimdirIndexReexpandRead`, `PimdirIndexMissingRead`, `PimdirIndexFeedRead`, `PimdirIndexHeldRead`, `PimdirIndexBodyRead` (at most `BODIES_MAX`), `PimdirIndexSummaryRead`, `PimdirIndexMessageRead`, `PimdirIndexThreadRead` and `PimdirIndexGoneRead`; its one write is `PimdirIndexWrite`. A run is one transaction: a consumer answers every request of it inside one write transaction, applies each write in order as it comes, every read after it seeing it, and commits when the run completes with `PimdirIndexRefreshOutput`: the cursor it recorded and whether the feed was exhausted, so a caller runs again or stops within its deadline. `PimdirIndex::refresh` SHALL be that coroutine answered through the canonical statements, so the reference implementation and an app run one fold.

### Requirement: A load states what it needs
In its first sentence, `PimdirCollectionLoadParams` SHALL carry the `PimdirLoadSelection` that `PimdirYield::WantsLoad` carried. The rest is unchanged.

### Requirement: A write answers what the merge recorded
`PimdirSourceStore::write` SHALL answer a `PimdirWritten` (`conflicted`, the handles whose upsert the write recorded as a divergence on the item; `overruled`, each body a policy did not adopt with the key of the retained item keeping it), and `serve` SHALL answer `PimdirBatchWrite` with it. A storage of its own recording nothing beyond the ops answers `PimdirWritten::default()`.

### Requirement: A storage answers only bodies it read
In its first sentence, a storage SHALL answer `PimdirBodyVerify`, where it answered `PimdirYield::WantsVerify`. The rest is unchanged.

### Requirement: A lookup answers every holder with its witnesses
In its first sentence, the output of `PimdirObjectLookup` SHALL carry what `PimdirArg::LookupObject` carried. The rest is unchanged.

### Requirement: A run records its pushes in bounded chunks
In its first paragraph, a sync SHALL ask one `PimdirChangePush` per chunk, each followed by the `PimdirBatchWrite` recording its outcomes, and the bound is `PIMDIR_SYNC_PUSH_CHUNK`. The rest is unchanged.

### Requirement: A resumed round lists its head first
In its first sentence, the heads a connector lists are `PimdirRemote::heads` and `PimdirSyncParams::heads`. The rest is unchanged.

### Requirement: A page that cannot be resumed past is refused
The error is `PimdirListingError::Unresumable`, where it was `PimdirArgError::UnresumablePage`. The rest is unchanged.

### Requirement: A delta page is the last
The error is `PimdirListingError::Unresumable`, where it was `PimdirArgError::UnresumablePage`. The rest is unchanged.

### Requirement: A body is verified before it is pushed
The sync SHALL ask `PimdirBodyVerify`, where it yielded `PimdirYield::WantsVerify`, answered by the bodies that read whole. The rest is unchanged.

### Requirement: A rebuild reads every page before its one batch
The errors are `PimdirListingError::Unresumable` and `PimdirListingError::Incomplete`, where they were `PimdirArgError::UnresumablePage` and `PimdirArgError::IncompleteListing`. The rest is unchanged.

### Requirement: A Full item whose body fails its name is fetched again
The upgrade SHALL ask `PimdirBodyVerify` before anything else but its load, where it yielded `PimdirYield::WantsVerify`. The rest is unchanged.

### Requirement: A store never collects itself
In the paragraph on the public running count, a runner of its own answering an engine through `serve`, where it was `service`, SHALL hold a `PimdirRunning` from the first resume to the last. The rest is unchanged.

## REMOVED Requirements

### Requirement: One error for a broken coroutine contract
io-free panics on an answer of another kind or a missing one. What a connector can break is `PimdirListingError`.

### Requirement: A completed coroutine does not resume
io-free's driver and pump refuse it for every coroutine.

### Requirement: A state is named for what the coroutine is doing
A verb is an `async fn` and names no state.
