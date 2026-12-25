---
cairn: spec
capability: coroutine
status: current
---

# Coroutine

Every verb in the crate is an io-free coroutine, a plain `async fn` taking an `Io<V>`: it asks one request at a time and a host pumps it, answering each (`io_free::pump::Pump`), until it completes with its output. The engine performs no I/O of its own, which is what the contract is for: the store and the remote are requests of a vocabulary the host composes, never traits injected into the engine. The index's refresh and walk ([search](search.md)) are coroutines on the same terms, over requests of their own.

The rules here are about the contract itself, not about what any one verb decides. What the verbs decide lives under [sync](sync.md), [upgrade](upgrade.md), [rekey](rekey.md), [mutate](mutate.md), [hub](hub.md) and [storage](storage.md). What is asked and answered lives under [seam](seam.md).

The five verbs are `pimdir_open`, `pimdir_upgrade`, `pimdir_mutate`, `pimdir_sync` and `pimdir_rekey`. `pimdir_open` is the one with no capability file of its own, because it decides nothing: it is the offline read, a `PimdirCollectionLoad` of a whole collection answered straight back to the caller, and it exists so a consumer projecting a replica needs no second code path for "read it without touching the network". Its rules are the contract's own.

### Requirement: An offline read is a verb
Reading a collection without a remote SHALL go through the same requests as everything else (`pimdir_open`), rather than through a direct storage call. A consumer holding the engine holds one way to reach a replica, so a projection built offline and one built during a sync cannot drift apart, and a storage implements one seam rather than a seam plus a back door.

`pimdir_open` SHALL scope its load to the whole collection: it is one of the two verbs that reason about what is *missing* from a replica rather than about named rows, its answer being the projection itself.

### Requirement: The store and the remote are two seams
The engine SHALL ask the store through `PimdirCollectionLoad`, `PimdirObjectLookup`, `PimdirBodyVerify` and `PimdirBatchWrite`, and the remote through `PimdirCollectionEnumerate`, `PimdirItemFetch` and `PimdirChangePush`, each group with its slot (`PimdirStoreSlot`, `PimdirRemoteSlot`), its bound (`PimdirStoreIo`, `PimdirRemoteIo`) and its vocabulary (`PimdirStoreSeam`, `PimdirRemoteSeam`), so a host serves one and leaves the other to someone else. `PimdirEngine` SHALL compose the two for a host serving both. `pimdir_open` and `pimdir_mutate` SHALL be bound by the store alone.

A verb's future SHALL be `Send` over an answer slot that is, so a host may run each of several engines on a thread of its own (src/coroutine.rs `a_verb_is_send`).

### Requirement: A host failure ends the run outside the engine
An output SHALL carry no failure of the host: a host that cannot answer drops the engine and returns its own error. What landed stays, and nothing is written on the way out.

#### Scenario: The remote fails on a second page
- GIVEN a sync whose first page landed
- WHEN the remote fails the next listing and the host drops the engine
- THEN the lent report holds what the first page did, and the round stays open at its cursor

### Requirement: The report of a sync is lent
`pimdir_sync` SHALL write its report in the `PimdirSyncReport` its caller lends, reset when the run starts, so a run paused or failed midway leaves there what its landed pages did (pimdir SYNC §5).

### Requirement: A listing no run can act on is a typed error
A page a sync or a rekey cannot land SHALL complete it with a `PimdirListingError`, `Unexpected` (a head answered where none was asked, or refused where it cannot be), `Unresumable` or `Incomplete`, since a connector, not a driver, breaks it. `pimdir_mutate` answers a `PimdirMutateError`, and `pimdir_open` and `pimdir_upgrade` cannot fail inside the engine, so they answer their output bare. An answer of another kind than the request's, or a resume past completion, is a bug of the host's code, which io-free refuses for every coroutine.
