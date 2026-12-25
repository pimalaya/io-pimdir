---
cairn: spec
capability: sync
status: current
---

# Sync

`sync` reconciles one collection's local replica against one remote through a three-way merge of Local, Base and Remote per placement, keyed on the handle. Flags merge element-wise and never conflict; only divergent mutable content is kept as a conflict. It is tuned by `PimdirSyncOptions`.

It reconciles what the replica holds and never fetches a payload: every member a listing carries arrives named by its meta, raising a placement to its body is [upgrade](upgrade.md)'s, and rebuilding a collection onto a new handle space is [rekey](rekey.md)'s. A listing is a delta from the checkpoint or a round over a scope, answered page by page, each page landing in one write (pimdir SYNC §4, §5).

### Requirement: Three-way reconcile
The engine SHALL merge each candidate placement over `(local, base, remote)`, pushing local-won changes and pulling remote-won changes, comparing per-placement identities (the flag set and, for mutable-content backends, a content revision) rather than raw bytes.

### Requirement: Push-outcome discipline
The engine SHALL confirm a push with the remote before rewriting local state: a flag, content, delete or create push is stashed and applied only on an `Accepted` outcome; a `Rejected`, `Refused` or unreported outcome leaves the placement dirty, tombstoned or provisional, a `Rejected` or unreported one pushed again by the next sync, a `Refused` one held (below).

### Requirement: Push direction
`PimdirSyncOptions.push` SHALL be the master push switch. When false the source is treated read-only: local flag and content changes are kept dirty and never pushed, remote-won changes are still pulled, and a local delete is applied to the replica only. When true, the `PimdirPushRights` refinement SHALL gate each push kind independently.

#### Scenario: Read-only source keeps local edits
- GIVEN a placement with a locally-changed flag set and `push = false`
- WHEN the collection is synced
- THEN the engine emits no push and the placement stays dirty

### Requirement: Granular push rights
`PimdirSyncOptions` SHALL carry a `PimdirPushRights` refinement with an independent boolean for each push kind (`flags`, `content`, `add`, `remove`), defaulting to all-permitted. When `push` is true, the engine SHALL derive a push of a given kind only when the matching right is permitted; a forbidden push kind is treated like the read-only path for that kind alone (the local change is kept pending and never pushed, and a forbidden delete is not applied to the replica), while other kinds still propagate.

#### Scenario: Flags allowed, deletes forbidden
- GIVEN a source with `push = true`, `rights.flags = true`, `rights.remove = false`
- AND a placement with a locally-changed flag set and another locally tombstoned
- WHEN the collection is synced
- THEN the flag change is pushed
- AND no remove is pushed, and the tombstone is retained (not dropped) for a later sync

### Requirement: Per-item delta events
The sync SHALL emit a `PimdirSyncEvent` for each per-item outcome it produces (a member added, its flags changed, its content changed, it vanished, it conflicted, a create the remote accepted, or a body a policy did not adopt) in order, and carry them on `PimdirSyncReport.events`, each once the write recording it committed (see "An event follows its commit"). Events are spine-level data (a handle, no body), so emitting them enters no I/O. Hooks and richer reporting ride the events; the report's counters summarise them.

#### Scenario: A remote add emits Added
- GIVEN a remote that lists a member absent locally
- WHEN the collection is synced
- THEN the report carries a single `Added` event for that handle

#### Scenario: An accepted create is reported under its assigned handle
- GIVEN a locally-created member the remote accepts and assigns a handle
- WHEN the create is confirmed
- THEN the report carries a `Created` event for the server-assigned handle

### Requirement: Headless conflict resolution
`PimdirSyncOptions` SHALL carry a `PimdirConflictPolicy` (`Manual`, `PreferLocal`, `PreferRemote`, `KeepLocal`; default `Manual`) applied when content diverges on both sides of a based placement. `Manual` marks the placement conflicted and waits for the consumer's resolution, an `Edit` naming the diverging body in `resolves` ([mutate](mutate.md)), recording the observed remote revision as `conflict_revision` and the diverging remote body as `conflict_object` beside it. `PreferRemote` pulls the remote, the local edit it drops kept by the write as a retained item and reported `Overruled` (pimdir SYNC §5, §9, vectors/sync/14); a pull the write cannot let replace another source's body is recorded as the item's conflict instead and reported `Conflicted` in place of `ContentChanged` (vectors/sync/83). `PreferLocal` keeps the member's body and pushes the local one over it ("PreferLocal keeps the body it pushes over" below), and falls back to `Manual` when the source may not push content. `KeepLocal` is `PreferLocal` for a source the store is authoritative over: a remote revision the base does not hold is a divergence whether or not a local body is staged, settled as `PreferLocal` settles one, the store's body pushed over the member's and the member's kept and reported `Overruled`, a member carrying no body recorded as `Manual` records it, and a placement holding no body pulled as any (pimdir SYNC §5, D2 of the-freeze-plan; vectors/sync/174, 175, both failing before it). It governs content alone: a flag change and a deletion made on that source's remote alone merge and propagate as under any policy, nothing pushed back nor re-created (owner decision of 2026-11-25; vectors/sync/224, 225). No policy settles against a body nobody read ("No policy settles against an unread body" below). Immutable-content backends report no revision and so never reach a content conflict.

#### Scenario: PreferRemote discards the local edit
- GIVEN a based placement edited locally and changed on the remote, `conflict = PreferRemote`
- WHEN the collection is synced
- THEN the remote content is pulled, the local body is a retained item, and the run reports `ContentChanged` and `Overruled`

### Requirement: A move delivers exactly one copy
A move is staged as a `Created` placement in the target plus a `Tombstone` in the source, each derived by its own collection's sync in whichever order the consumer runs them, and both halves can deliver the item on their own (pimdir SYNC §5). The create delivers by a server-side copy from its origin, or by uploading the body when the store holds it. The remove delivers by relocating the member into its destination, and is a plain delete once the destination holds the identity: `PimdirChange::Remove` carries the `link_id` its destination would receive, and a connector SHALL relocate only while that destination does not already hold it. A copy the target held before the move is not the move's delivery: a remove whose destination's create is minted (mutate.md) carries no `link_id`, so the connector relocates (vectors/sync/48). A connector that cannot relocate SHALL reject a remove carrying a destination rather than delete (SYNC §4): the destination has not received the member, and a delete would take the only copy.

Origin and destination are what the store derives from its bindings, never columns of the engine's own (SYNC §3): a `Created` placement's origin is where the same source binds the identity with a base present and, when the placement has a body, that body as its base; a `Tombstone` placement's origin is its destination, the collection where the same source holds a pending create of the identity, under that create's handle. Both pair a key with a create keyed by it or by the key minted over its provisional handle, the bare key first (`origin_for_link`, `destination_for_link`, vectors/sync/48 and 49). The engine SHALL derive `Remove { to }` from a tombstone's origin and `Add { origin }` from a create's, and SHALL rely on nothing it staged itself surviving a store round trip.

A relocated member is listed by the target's next listing under a new handle, and the page naming it lands the create rather than minting a second copy. A create holding neither an origin nor a body cannot deliver: it stays visibly pending until the consumer restages it, and the engine derives no push for it. Neither half may be dropped in favour of the other. A mutation of a placement no link id names is refused (mutate.md), so every tombstone with a destination carries a link id.

#### Scenario: The target syncs first
- GIVEN a linked member moved into a target
- WHEN the target's sync copies it, then the source's sync derives its remove
- THEN the destination already holds the link id, so the source is deleted rather than relocated, and the target holds exactly one member

#### Scenario: The source syncs first
- GIVEN the same move, the target's member not hydrated
- WHEN the source's sync runs first
- THEN the remove relocates the member, and the target's next listing carries it with its meta, the page naming it landing the pending create under the arrived handle: exactly one member

#### Scenario: A connector that cannot relocate
- GIVEN the same move over a connector answering no relocation
- WHEN the source's sync runs first
- THEN the remove is rejected and the tombstone stays; the target's sync copies from the origin, and the source's next remove, its destination no longer pending, is a plain delete

#### Scenario: A body-less move beside a held copy
- GIVEN a member holding no body moved into a target already holding its identity, the create minted
- WHEN the source syncs first, or the target does
- THEN the remove relocates carrying no link id, or the create copies from its origin and the remove is a plain delete: the target holds both copies and the move loses nothing

### Requirement: A lost push record can abandon a move
Where a move's staged edit rides ahead of its remove, a crash between the update being serviced and the write recording it SHALL leave the move abandoned rather than half-applied: the next run enumerates a revision the tombstone's base does not name, and an enumerate carries a revision and no body, so the replayed echo is indistinguishable from a remote edit. Edit-beats-delete SHALL then win, replacing the tombstone with a fresh pull, and the member SHALL stay in the source collection, live and clean at the pushed revision.

This is the conservative reading and the only one available: the alternative is deleting content on the strength of a revision the replica cannot account for. Nothing is lost either way. The edit landed, the member is where it started, and the consumer is free to stage the move again.

A move carrying no staged edit is unaffected. Its remove relocates the member, so a lost push record leaves the next enumerate listing nothing for the handle, and the tombstone is dropped as a delete both sides already agree on.

#### Scenario: A crash between a move's edit and its record
- GIVEN a member with a staged content edit, moved into a target
- WHEN the update the move pushes ahead of its remove lands and the write recording it is lost
- THEN the next run reads the revision as a remote edit, the tombstone is replaced by a fresh pull, and the member stays in the source collection

### Requirement: A read-only source reverts a local delete
Where `PimdirSyncOptions::push` is false a local delete can never propagate and the replica mirrors the source, so the merge SHALL treat the tombstone as a refused delete (below), reverted for a source alone in its collection. Applying it and waiting for a later enumerate to re-add the member only works against a complete snapshot: an incremental enumerate never lists an untouched member again, so the dropped row would never come back, leaving the replica permanently short of an item the source still holds. Reverting also keeps whatever the placement had cached.

What the revert undoes is the delete alone, and the placement lands on what it still owes: see the refused-delete rule below.

#### Scenario: A delta enumerate
- GIVEN a read-only source with a locally deleted member, unchanged upstream, owing nothing else
- WHEN an incremental enumerate lists nothing
- THEN the placement is written back clean, keeping its body

### Requirement: Both axes reconcile, every run
The flag axis SHALL run for every placement present on both sides, including one whose content axis derived a push. A push result is matched by handle, so one handle yields at most one change: the flag axis withholds its own push in that case, but still merges and writes. Skipping it outright loses a remote flag change until some later run happens to list the item again, which an incremental enumerate may never do.

A content push accepted in the same run SHALL rebase the placement the flag merge wrote, never the one read before it (pimdir SYNC §5): the engine keeps one pending entry per handle and the flag axis refreshes it whenever it writes the handle, so the row an acceptance lands is the last one the merge wrote and the pulled flag survives the rebase.

#### Scenario: A remote flag change beside a local content edit
- GIVEN a placement with a staged content edit whose remote also changed a flag
- WHEN the sync derives the content push
- THEN the merged flags are written in the same batch

#### Scenario: The push is accepted
- GIVEN the same placement
- WHEN the content push is accepted
- THEN the last row written for the handle holds the pulled flag and the pushed body as its base

### Requirement: A re-listed member is not a pull
A member a page lists again with the flags and the meta the store holds for it SHALL derive no write, no event and no count: nothing changed. One listed with other flags merges them; one whose meta moved, its revision not, carrying no body or the one its base holds, has its summary and sort key refreshed in the page's write, no event reported (one carrying another body is a remote edit, below). A base-less row holding a body whose member a listing no longer carries, a create-collision conflict whose remote side went, SHALL be resurrected as a `Created` placement, as a based edit is: new content beats a delete; a base-less row holding none is dropped.

### Requirement: A carried body is a remote edit under an unmoved revision
A member carrying, at the revision its base names, a body differing from the one that base holds SHALL be read as a revision the base does not hold (pimdir SYNC §5, owner ruling Q1 of 2026-11-25): a DAV server may edit a resource without moving its ETag, and the listing carries the edit. `PimdirPlacement::moved_by` decides it for the page's naming (`name_members`, which then leaves the summary and sort key to the content axis), the content axis (`reconcile_content`, an item conflict included) and a tombstone's revive: pulled when nothing is staged (vectors/sync/237), the both-changed case under the source's policy when a local edit is, `Manual` recording the conflict at the base's own revision with the carried body as `conflict_object` and pushing nothing (238), `PreferLocal` keeping the carried body as a retained item before pushing gated on that revision (239), a tombstone revived rather than its `Remove` pushed (240), and `PreferRemote` pulling it with the local edit it drops kept, the hub telling that pull by the base's body when its revision did not move (242). Bodies compare by object hash. A member carrying no body, and a base naming its revision and no body, leave the revision alone deciding.

#### Scenario: A card edited on its server under its ETag
- GIVEN a card synced at `r1` holding `c1`, a local edit `c2` staged
- WHEN a listing names it at `r1` carrying `c3`
- THEN under `Manual` the binding is conflicted at `r1` holding `c3` and no `Update` is pushed

### Requirement: A refused change is held by its key
A `PimdirPushOutcome::Refused { reason }` SHALL write, in the batch recording the chunk's outcomes, a `PimdirWriteOp::RefusePlacement` naming the collection, the handle pushed, the change's key and the reason, count in `PimdirSyncReport::refused` and report `PimdirSyncEvent::Refused { handle, reason }` once that write committed (pimdir SYNC §5). A change the merge derives under the key a refusal standing on its binding names (`PimdirLoaded::refused`) SHALL NOT be pushed: its stashed outcome is dropped, the placement left as the merge wrote it, and the run counts it in `refused` and reports `Refused` with the standing reason with its next write, every run while the refusal stands. A change derived under another key (a body edited, a flag set changed) SHALL be pushed as any other. An `Accepted` outcome for a handle a refusal stands on SHALL write a `PimdirWriteOp::ClearRefusal` of it before the writes settling the push. A refusal goes with its binding: a withdrawal, a landing, a superseded or rekeyed handle.

#### Scenario: A create refused for good, then edited
- GIVEN a pending create the remote answers `Refused`
- WHEN it syncs again unchanged, then once its body is edited
- THEN the first run records the refusal and reports it, the second pushes nothing and reports it again, the third pushes the edited `Add` under its new key, and, accepted, the binding under the assigned handle holds no refusal (vectors/sync/162 to 164; 162, 163 and 166 failed on the old engine: no event, the same `Add` and the same `Remove` pushed again)

#### Scenario: An accepted update clears the refusal
- GIVEN a binding a refusal of an earlier edit stands on, the card edited again
- WHEN the `Update` under the new key is accepted
- THEN the binding is rebased and holds no refusal (vectors/sync/165, which failed on the old engine: the refusal stood)

### Requirement: A refused offered create is bound with its refusal
A create the store offers a source binding nothing of the item (SYNC §3, §9), refused for good, SHALL be upserted as that source's pending create, under the provisional handle it was pushed under and with no base, in the write recording its refusal and before the `RefusePlacement`, so the refusal stands on a binding and holds the create by its key (SYNC §5, D6 of pimdir's the-draft-14-lines).

#### Scenario: Another source holds the card
- pimdir vectors/sync/171, failing on io-pimdir 58f907e ("bindings rows differ")

### Requirement: A rejection counts for a pushed handle only
`PimdirSyncReport::rejected` SHALL count a `Rejected` outcome once per handle the chunk pushed, on the terms `pushed` counts an accepted one: a result naming a handle nobody pushed, or naming one twice, cannot inflate either.

### Requirement: A vanished local edit is re-staged as a create
A member absent from a complete enumeration, or listed vanished by a delta, whose placement holds a body its base does not SHALL NOT be dropped: new content beats a delete on both sides (pimdir SYNC §5, vectors/sync/16). The merge SHALL write a `Superseded` drop of its handle and a `Created` upsert under the link id's provisional handle (`PimdirLinkId::provisional`, `U+0001` then the link id), body, flags, summary and sort key kept, base and origin gone, reporting `Vanished` and counting the pull; the next run adds it, no push going in the same run. A placement whose body its base holds is dropped `Deleted` as before.

#### Scenario: The server deleted what was edited offline
- GIVEN a placement edited locally whose member a complete enumeration no longer lists
- WHEN the collection is synced
- THEN its handle is dropped `Superseded`, the body sits on a `Created` placement under the provisional handle, and the next sync appends it

### Requirement: A create waits for the page that lands it
A `Created` placement SHALL derive no `Add` from a page before the last of a round, nor from a delta while a round is open (pimdir SYNC §5, vectors/sync/25): a page not landed yet may carry the create arrived, by a relocation or an add whose record was lost, and the page naming it lands the create; pushing first lands two copies. A member a page lists in the same run is named before any create is derived, so a page carrying the arrival lands it rather than pushing (vectors/sync/21). A pending create carrying no origin whose summary `date` the run's scope excludes SHALL wait for a round whose scope holds it, an arrival relocated with its `Date` kept being listed by no page of that scope, and is named in `PimdirSyncReport::waiting` as `OutOfScope` (vectors/sync/43). A mutable arrival carrying a body other than the staged one SHALL land as the both-changed case (pimdir SYNC §6): its base holds neither body nor revision, the staged body and the arrival's flags stay, and the policy decides. Landing it on the arrival's body as the base read the staged body as an edit and pushed it over a body the two never agreed on.

#### Scenario: A copy into a collection never listed
- GIVEN a pending create in a target whose first listing carries other members
- WHEN the target is synced
- THEN those members are named by the page that lists them and, none being its arrival, the create is pushed once the round's last page has landed

#### Scenario: An old message relocated into a scoped target
- GIVEN a pending create dated August and a run over a scope since September
- WHEN the round's last page lands without it
- THEN no `Add` is derived and the report names it waiting, out of scope

#### Scenario: Two servers holding one identity under two bodies
- GIVEN a source holding a card and a second source whose server holds the same `UID` under another body, the hub offering the first as a pending create
- WHEN the second source syncs under `Manual`
- THEN the create lands conflicted, its body the staged one and the server's recorded as the divergence, the base holding no body, and nothing is pushed

### Requirement: A minted key is recognised once
`PimdirLinkId::landed_hint` SHALL answer the hint whose arrival lands a create of the key (SYNC §3, §6): the key itself when it is no minted one (`is_minted`, `dup:` leading it), else the hint among `minted_from` that is no minted key and mints it over its own provisional handle, else none. `is_landable` SHALL read it, and the engine SHALL find the pending or delivered create a listed hint lands, to land it or to report the member minted apart from it, by it alone, the create keyed by the hint first. The rekey's copies stay `minted_from`'s, over any handle.

#### Scenario: A hint holding `#`
- src/placement.rs `a_key_names_the_hint_that_lands_it_or_none`: `a#b@x` and its key minted over its provisional handle name `a#b@x`; one minted over `7#8`, that key minted again, and a key minted twice over its own handle name none

### Requirement: An item-level conflict is held, a binding conflict is reconciled
`reconcile_content` SHALL take its conflict branch for a placement carrying a `conflict_revision`, the divergence between this source and its own remote. A `Conflict` placement carrying none is the item's cross-source conflict projected onto this source ([hub](hub.md)): it SHALL derive no push, a pending create under it included, until a person's resolution (an `Edit` stating `resolves`, [mutate](mutate.md)), an overruling `Edit` or a `Remove` settles the item (pimdir SYNC §3, §7). A remote revision its base does not hold SHALL still be recorded, whatever the conflict policy: the binding is marked conflicted with that revision and its diverging body wanted, reported as `Conflicted`, since an incremental enumeration never lists the member again (pimdir SYNC §5, vectors/sync/33).

#### Scenario: Two sources diverged under `manual`
- GIVEN an item flagged conflicted by the hub, every binding projecting `Conflict` with no revision
- WHEN either source is synced and its remote lists nothing new
- THEN nothing is pushed and nothing is re-marked, until a person's resolution through one source settles it

#### Scenario: A server edit lands while the item is conflicted
- GIVEN an item flagged conflicted by the hub, and one source's remote listing the member at a revision past that binding's base
- WHEN that source is synced
- THEN the binding is marked conflicted with the listed revision, its body wanted, and the run reports one conflict

### Requirement: A push is counted when it matched
`PimdirSyncReport::pushed` SHALL count the changes this run derived and the remote accepted, not the results the consumer reported: a result naming a handle nobody pushed, or naming one twice, cannot inflate it.

### Requirement: A run records its pushes in bounded chunks
A sync SHALL push its derived changes in bounded chunks, asking the write of what a chunk produced before the next chunk is pushed: one `PimdirChangePush` per chunk, each followed by the `PimdirBatchWrite` recording its outcomes. The bound is the engine's (`PIMDIR_SYNC_PUSH_CHUNK`), not a consumer option, because what it bounds is a crash window rather than throughput.

Pushes stay at-least-once, but the window is one chunk rather than one run: a crash between a serviced push and the write recording it replays only the chunk whose write never landed, since every earlier chunk is already recorded and a later one was never sent. A driver therefore MUST NOT assume one push and one write per run; the reference client answers requests in a loop and needs no change.

Only the handles of the chunk being serviced SHALL be resolved when its outcomes land: a handle a chunk never reported on is left pending exactly as before, and a later chunk's handles are still waiting for their own outcome.

#### Scenario: A crash after the first chunk
- GIVEN a run deriving more changes than one chunk holds
- WHEN the first chunk is pushed and recorded, and the write recording the second chunk is lost
- THEN the placements of the first chunk are recorded clean, and only the second chunk's are still pending

### Requirement: The checkpoint lands in the last write
The checkpoint, a delta's or the one a round closes with (`CloseRound`), SHALL land in the write that follows the final chunk, and SHALL stay the pre-push one, which is what makes the engine's own echo re-listed by the next delta enumeration. An intermediate chunk's write SHALL NOT carry it, so an interrupted run resumes from the same cursor rather than from one claiming its unrecorded pushes were seen. A page's resume cursor and the checkpoint an open round carries are not the source's checkpoint: they land with their page (`SetRoundCursor`), in the write after its last chunk.

### Requirement: A delta that moved nothing writes nothing
A delta's `SetCheckpoint` SHALL be left out when the checkpoint its page carries is the one the source holds, which the write would set to itself. A last write left with no op, a delta that found nothing under an unmoved checkpoint, SHALL NOT be yielded: the run goes on as if an empty write had landed, so it takes no transaction, no lock and no `fsync`. A write before the last, a push chunk's and a round page's, is yielded as before. A delta whose checkpoint moved still lands it, and one pulling or pushing under an unmoved checkpoint writes its placements alone.

A connector whose source's state did not move hands back the checkpoint it was given (an IMAP `HIGHESTMODSEQ`, a JMAP state, a DAV sync token unchanged), so a sync over many collections that finds nothing costs reads alone: on the 517k Enron bench (3,311 Maildir folders), one `fsync` and one write transaction per collection had been 3,312 `fsync`s, 1.2 s of the no-op's 5 s.

#### Scenario: A mailbox nothing happened in
- GIVEN a source holding checkpoint `c0` and a delta answering no member, no vanished handle and `c0`
- WHEN the run completes
- THEN it asked no `PimdirBatchWrite` (src/sync.rs `a_delta_finding_nothing_under_the_same_checkpoint_writes_nothing`, which failed before the change: one write holding `SetCheckpoint` to `c0`)

#### Scenario: The checkpoint moved, nothing else
- GIVEN the same source and a delta answering nothing but `c1`
- THEN the run yields one write, `SetCheckpoint` to `c1` (src/sync.rs `a_delta_finding_nothing_under_a_new_checkpoint_lands_it`)

#### Scenario: A pull under an unmoved checkpoint
- GIVEN the same source and a delta answering a flag change and `c0`
- THEN the write upserts the placement and carries no `SetCheckpoint` (src/sync.rs `a_delta_pulling_under_the_same_checkpoint_writes_the_pull_alone`)

### Requirement: A settled collection may be left unsynced
`PimdirSourceStore::settled_collections` SHALL answer, for its source, the collections where a run that lists nothing new derives nothing, each with the coverage its checkpoint serves: the source holds a checkpoint and a coverage there and no round is open, no binding of it owes a push or holds a refusal, no live item lacks it, and no supersession names an item there (spec/queries/storage/owner/settled_collections.sql). It SHALL refuse a store another engine version wrote, as a load does. Such a run pushes nothing, writes nothing and reports nothing when its caller also knows three things: its source states no change since that checkpoint, it asks the coverage's scope, and it asks no full listing. A caller holding all three MAY leave the collection unsynced; one missing any syncs it as before. A load naming no link reads no hub, so a run that does sync a settled collection costs two read transactions and no write.

On the 517k Enron bench (3,313 Maildir folders), the no-op sync went from 95 ms to 75 ms with every folder synced, and to 21.5 ms with the settled ones skipped (`PIMBENCH_SKIP=1`), against `notmuch new`'s 50 ms on the same store and core. The read takes 2 ms on the 1M store (6,622 collections).

#### Scenario: A clean collection is settled
- GIVEN a source that synced two collections fully
- WHEN the read runs, then each is synced against an empty delta under its checkpoint and coverage
- THEN both are listed with their coverage, and each run yields one enumerate, no write, no fetch, no push and a default report (tests/settled_collections.rs `a_settled_collection_derives_nothing_from_an_empty_delta`)

#### Scenario: Anything owed leaves a collection out
- GIVEN the same, then one of: a flag edit or an add staged, a push refused, a second source's item this source lacks, a round left open, a round closing with no checkpoint, a supersession naming an item there
- THEN that collection is not listed and the other still is (tests/settled_collections.rs)

#### Scenario: The differential oracle
- GIVEN every end state of 20,000 generated multi-source scenarios
- WHEN each collection the read lists is synced against an empty delta
- THEN none yields a push, a write or an event (.pimdir-night/sync-diff `--features settled`, the night of 2026-11-23)

### Requirement: Every change carries an idempotency key
A `PimdirChange` SHALL be a `PimdirChangeKind` (what the remote is asked to do, the four verbs that were the change itself) plus the `PimdirChangeKey` naming it. The key SHALL be derived as pimdir SYNC §4 fixes it, so two engines over one store key one change alike and every vector's key reproduces: FNV-1a 64 bits over fields each followed by one `0x00` byte, rendered as sixteen lowercase hexadecimal digits; the fields being the collection id, the handle, the kind as `add`, `remove`, `set-flags` or `update`, then the kind's own, an optional value as the field `1` followed by the value or the field `0` alone, and a flag set as the field `unknown` or the field `known`, the count in decimal ASCII, then each flag in code point order. `add` folds the link id, the flags, the origin as `1`, its collection and its handle or `0` alone, then the object hash; `remove` the destination; `set-flags` its `add` set then its `remove` set, each a known flag set; `update` the object hash. The same derived change SHALL key the same on every run, and changes differing in any of those SHALL key differently.

A precondition is deliberately not part of it: `if_match` states what the change was attempted against, not what it makes true, and a retry of one operation is one operation.

The split is what keeps the key honest. `PimdirChange::new` is the only way to make one, so a change cannot exist without a key; the engine derives a *kind* and keying it is the last thing that happens to it, so there is no state in which a keyed change is half-built or names something other than what it carries.

Recording the key is what makes the at-least-once contract actionable for every kind: an add could already be recognised by its `link_id`, but a flag set, a content update and a remove carried nothing a consumer could log to recognise a replay of *this* operation.

#### Scenario: A replayed change keys the same
- GIVEN a change an interrupted run pushed
- WHEN the next run derives it again from the same local state
- THEN it carries the same key, and the consumer recognises the replay

### Requirement: An enumeration is ordered by handle
`PimdirRemoteSnapshot::items` SHALL be sorted by handle and SHALL list each handle at most once (pimdir SYNC §4). The merge walks it beside the local placements in that order rather than indexing it, which is what keeps a whole-collection sync from copying both key spaces to join them.

The engine SHALL NOT depend on a consumer honouring this: a snapshot that arrives unsorted is sorted, and a handle listed twice is collapsed to its first item, so getting it wrong costs a pass rather than correctness. `PimdirHandle` orders as bytes, so an IMAP SEARCH's ascending UIDs are not sorted under it (`"10"` sorts before `"9"`), and a connector handing them over numerically is one the engine sorts on every run.

#### Scenario: An unordered enumeration
- GIVEN a snapshot whose items arrive in any order
- WHEN the collection is synced
- THEN it derives exactly what the same snapshot sorted derives

### Requirement: The merge joins the two sides rather than copying them
The merge SHALL pair local placements with remote items by walking both in handle order, taking each placement rather than copying it per candidate. A copy SHALL be made only where a write takes ownership of one.

This is a shape requirement rather than a behaviour one, and it is stated because the shape is what the cost is: the candidate set, the order it is merged in and every change derived from it stay exactly as they were, and the property comparing a delta run against a full one is the guard on that.

A delta snapshot keeps its own rule for which of the joined handles is a candidate: the ones it reported changed or vanished, plus every locally non-clean handle, whose pending push it would otherwise never revisit. A never-based one (a staged create) is a candidate with no remote state to merge against, since the enumeration will not mention it until it lands.

### Requirement: A write batch is bounded and cut between candidates
The merge SHALL hand a write batch over once it holds `PIMDIR_SYNC_WRITE_CHUNK` writes, rather than holding one write per member until the last candidate is resolved. What this bounds is memory rather than a crash window: a lost batch costs a re-merge, where a lost push costs a round trip. It is 4,096 (1,024 until 2026-11-21), above a page of 1,000 new members, two writes each plus the round's, so such a page lands in one transaction; at 1,024 a page past about 510 new members split in two, 3,925 transactions for 3,535 pages on the 517k bench (pimdir the-write-path-before-the-freeze, prototypes-2026-11-21.md, item 4).

A batch SHALL be cut between candidates and never inside one. The writes one candidate derives are consistent only together: a vanished local edit is a `Superseded` drop of its handle beside the `Created` upsert carrying its body, and a cut between them would lose that body if the next batch never landed.

The checkpoint rule is unchanged and is what makes a partially merged run safe to resume: an intermediate batch carries no checkpoint, so a run interrupted mid-merge re-enumerates from the same cursor and re-derives whatever it had not recorded.

#### Scenario: A merge larger than one batch
- GIVEN a snapshot deriving more writes than one batch holds
- WHEN the collection is synced
- THEN the writes arrive in several batches, and only the last one carries the checkpoint

### Requirement: A refused delete is decided from the other sources
A local delete that cannot go, `push` false, `rights.remove` false, or a move's staged edit that cannot ride ahead of it (the move must not go without the edit, or the relocated member would carry the body the edit replaced), SHALL be decided from whether another source syncs the collection, which the consumer states through `PimdirSyncParams::beside_others` (pimdir SYNC §5). The std client answers it from `collection_sources`, the sources holding a binding or a checkpoint in the collection, this handle's own left out.

A source alone reverts: the delete alone is undone and the placement lands on what it still owes with whatever it had cached, `Conflict` while it carries an unresolved divergence, `Dirty` while it carries a staged body its base does not hold, and `Clean` when it owes neither. The move destination the tombstone carried SHALL be dropped with the delete it belonged to. A source beside another holds the tombstone as it is, since a revert would read as a resurrection there and the other source pushes the delete; the row stays in the trash until that source has dropped it. Either way the engine SHALL derive no push and SHALL NOT apply the delete to the replica.

Landing such a row `Clean` loses what the delete was not. The content axis derives a push from a dirty placement alone, so a staged body left clean is pushed by no later run and the replica keeps content the source has never heard of; an unresolved divergence left clean reads as an ordinary local body on the next run and is pushed over the remote it diverged from, deciding for the consumer the question they were asked; and a destination left on a settled row turns the next plain delete of that member into a relocation nobody asked for.

Reverting alone is what an incremental enumeration needs: a held tombstone hides a member the source still holds, and hides it for good, since a delta never lists an untouched member again. Holding beside others is what the hub needs: a revert states that this source still holds the member, which the hub reads as the item being alive (add-beats-delete across sources), clearing the deletion for every source and mirroring the item back to the one it was deleted on. There is no configured policy: the answer is a fact about the collection, not a preference.

Deletion is the only axis needing this. A refused flag or content change stays dirty and re-derives every run, but a refused delete has to be either undone or held.

#### Scenario: The two refusals agree
- GIVEN a tombstoned placement the source still holds
- WHEN it is synced with `push = false`, and again with `rights.remove = false`
- THEN both follow the same rule: reverted for a source alone, held beside another

#### Scenario: A staged edit outlives the delete
- GIVEN a placement with a staged content edit, then deleted locally, on a source that will not take the delete
- WHEN the collection is synced
- THEN the delete is reverted, the placement reads `Dirty`, and a later writable run pushes the edit

#### Scenario: A refused delete does not settle a divergence
- GIVEN a conflicted placement deleted locally, on a source that will not take the delete
- WHEN the collection is synced
- THEN the placement reads `Conflict` again, still waiting for the consumer's edit

#### Scenario: A reverted move goes nowhere
- GIVEN a move whose source half the source refuses
- WHEN the collection is synced
- THEN the placement lands clean with no destination, so a later delete of it is a delete

### Requirement: The flag axis settles the flag axis alone
Wherever the flag axis writes a placement it has settled, whether it pulled the remote set, rebased onto a shared move or recorded an accepted push, it SHALL leave the status where it found it while the content axis still owes a push for that placement, exactly as it leaves an unresolved conflict alone.

A placement owes a content push when it is dirty and points at a body its base does not hold, which is the one reading the content axis derives from. Landing it clean loses the edit outright rather than deferring it: the content axis derives from a dirty placement, so no later run derives anything for a row that reads as in sync, and the replica keeps a body the source has never heard of, with nothing left to say so.

The flag merge itself is unchanged. It runs for every placement present on both sides, folds remote-won flags in, and derives its own push under the same rights as before.

#### Scenario: A source that takes flags and refuses content
- GIVEN a placement with a staged content edit and a local flag change, on a source permitting flag pushes only
- WHEN the collection is synced
- THEN the flag change is pushed and recorded, and the placement still reads dirty with its staged body

#### Scenario: A remote flag change over a local edit
- GIVEN a placement with a staged content edit whose remote moved a flag
- WHEN the collection is synced
- THEN the merged flags are written and the placement still owes its content push

### Requirement: A conflict keeps the body it diverged from
A placement marked conflicted SHALL carry `conflict_object`, the remote body at the revision `conflict_revision` names, so the divergence can be read without asking the remote for it. Both SHALL be set together, taken together into the base when an edit resolves the conflict (see [mutate](mutate.md)), and dropped together when the tracked revision moves: a body that outlives the revision recorded beside it describes a version the server no longer holds, and a resolver trusting it would merge against a phantom.

The engine fetches nothing, so the body is requested rather than taken: marking a conflict marks the body wanted and the [upgrade](upgrade.md) pass supplies it. A conflict whose body has not yet landed is visible and unresolvable, as a placement named at `Meta` is visible and unreadable until its body lands.

Storing it is what lets resolution leave the process that found it. A resolver holding base, local and remote needs no credentials, no backend and no network, and a conflict between two hand-edited bodies is decided by a human long after the run that found it.

The hub round-trips both halves through `PimdirBinding`, on the per-source axis and independently of the cross-source `PimdirHubItem::conflict_object`.

#### Scenario: The diverging body is stored, not refetched by the resolver
- GIVEN a based placement edited locally and changed on the remote, `conflict = Manual`
- WHEN the collection is synced and the wanted body is supplied
- THEN the placement holds the remote body beside the observed revision, and base, local and remote are all readable from the store

#### Scenario: A remote that moves again invalidates the stored body
- GIVEN an unresolved conflict whose stored body matches its recorded revision
- WHEN a later sync observes a newer remote revision
- THEN the recorded revision advances and the stored body is dropped in the same write

### Requirement: Events report what the remote changed
A sync's `PimdirSyncEvent`s SHALL report what was pulled (`Added`, `FlagsChanged`, `ContentChanged`, `Vanished`), a divergence (`Conflicted`, the source's own or one its write records on the item, which replaces the `ContentChanged` of the pull the item did not take), an accepted add under its assigned handle or a create a page landed (`Created`), and a body a policy did not adopt (`Overruled { handle, link_id }`, naming the retained item), in order: `ContentChanged` names a body the item took, a joining member's a collection policy adopted included, and never one `prefer-existing` kept apart, the item keeping its own (`PimdirWritten::adopted`, `PimdirWritten::refused`, vectors/sync/182, 185), each once the write recording it committed, and nothing for an accepted flag, content or delete push (pimdir SYNC §5). An upgrade and a mutation report `Overruled` alone, on `PimdirUpgradeReport::events` and `PimdirMutateReport::events`; a rekey reports none.

### Requirement: A page names every member it carries
Every member a page lists SHALL be named in the page's write from its `PimdirRemoteMeta` (pimdir SYNC §4, §6), in handle order and against the whole collection, a page before the last loading the `Handles` it lists and the `Links` of the hints it carries: a hint a pending create of this source holds, keyed by the hint or by the hint minted over its provisional handle, the bare key first, lands that create (vectors/sync/50) (a `Superseded` drop of the provisional handle, the create under the listed handle, based on the reported flags, revision and carried body or else its own, its staged flags and body kept, reported `Created`); a free hint keys it and a held one is minted, the item inserted at `Meta`, or `Full` with a body the member carried, based on the reported flags, revision and body, reported `Added`. A member minted apart from a pending or a delivered create of this source holding its hint, their summaries disagreeing, SHALL be reported `PimdirSyncEvent::Disagreed { handle, link_id }` after its `Added`, `link_id` the create's (pimdir SYNC §5, §6, vectors/sync/111): the comparison cannot tell another message from the create's own named from a value its server decoded otherwise, and the create is then pushed beside the member, or, delivered, goes on waiting. A copy the store offers the source (`PimdirLoaded::offered`) is no create of its own and reports none (vectors/sync/93). A bound member's meta refreshes its summary and sort key when its revision did not move, a walked attachment mark kept while it holds its body, and a mutable member stating another hint is keyed afresh. A pull takes the member's meta, and the body it carried as its body and base at the listed revision, the level `Meta` when it carried none (vectors/sync/11); under `Manual` a carried diverging body lands in `conflict_object`. A remote edit past the base of a local tombstone revives the placement as such a pull, nothing pushing. A tombstone also holding a staged edit, a body its base does not, is the both-changed case and follows the conflict policy instead (pimdir SYNC §5): `Manual` revives it conflicted at the observed revision, `PreferRemote` pulls, `PreferLocal` pushes the staged body.

### Requirement: The merge is a module of its own
`Join`, `Merge` and `Candidate`, the walk of both sides in handle order and the delta rule narrowing it, live in `sync/join.rs`; the unit tests of every verb live beside their module in a `tests.rs`. A module with code and submodules is `foo.rs` plus `foo/`.

### Requirement: A run chooses its listing from the coverage
A sync SHALL read the source's checkpoint, coverage and round first, a `Handles` load naming none, and ask for one listing (`PimdirEnumerate`: a `PimdirListing` and a `PimdirScope`, pimdir SYNC §5): the open round resumed from its cursor when it lists the scope asked for and is a band round exactly when this run would list a band (`PimdirRound::band`); else a round, opened in the write of its first page, when no round ever closed a round is open over another scope or of the other kind, `full` is set, or the scope reaches outside the coverage, over the band alone when the connector's checkpoint is bound to no scope (`PimdirRemote::scope_bound`, `PimdirSyncParams::scope_bound`) and the band adjoins the coverage; else a delta from the checkpoint, recording the narrower coverage (`SetCoverage`) when the scope lies strictly inside it. A connector answering a round to a delta request has one opened over the scope; one answering a delta to a round request is merged as a delta. A cursor the source rejects (`PimdirEnumerated::CursorRejected`) restarts the round under a new id; a rejected delta checkpoint opens a round.

#### Scenario: A widening on IMAP
- GIVEN a coverage since September and a connector bound to no scope
- WHEN the scope widens to July
- THEN the round lists July to September alone, hands no checkpoint, and closes with the coverage since July, the checkpoint kept

#### Scenario: A round open as no band round
- GIVEN a round open over July to September that the store records as no band round
- WHEN a sync bound to no scope widens to July
- THEN it restarts the round as a band round rather than resuming it from its cursor

### Requirement: A round lands page by page
Every page SHALL land in one write: its members named and merged, the handles it listed stamped with the round's id after its upserts (`Stamp`), and, in the write after its last push chunk, its cursor with any checkpoint it carries (`SetRoundCursor`) or, on its last page, the round closed (`CloseRound`) with the checkpoint that page carried, else the one an earlier page carried, else the source's own, and the coverage of its scope or of the band's span; `OpenRound` leads the batch of the round's first page. A page before the last merges its members and vanished handles alone; a delta and a round's last page merge as a delta. A round interrupted between pages keeps what landed, and the report its caller lent ([coroutine](coroutine.md)) holds what those pages did.

#### Scenario: An interrupted round resumes
- GIVEN a round whose first page landed with the cursor `p1` before the connector failed
- WHEN the next sync runs under the same scope
- THEN it asks for the round from `p1`, and the last page closes it with the coverage of its scope

### Requirement: Absence means deleted in scope only
The deletes a round infers SHALL be the based bindings of its source no page of the round stamped and whose item's summary `date` falls in its scope, or is unknown and the round is no band round (`NULL`, an empty `date` a connector hands, or one that is no instant at seconds precision, being stored as `NULL` ([store](store.md)), so a round resumed in a later run and one opened and closed in the same run find the same members absent), read when its last page lands (`PimdirLoaded::unstamped`; for a round that page opens, the based placements it did not list), each handled as a vanished member is. A band round (`OpenRound { band: true }`, `sources.round_band`) SHALL infer no delete of an undated member: its date filter never returns undated mail, so the member is left to rounds over a whole scope and to deltas, and a vanished handle still applies to it; the in-memory rule (`RoundPlan::finds_absent`) and `list_unstamped_bindings` agree, the statement bound with `:narrowed` 0, `:enumerated` 0 and its `handles` slot empty, which the engine always binds; what a narrowed listing proves is applied after it ("A narrowed listing proves only what its enumeration lacks" below). A placement out of scope is neither dropped, pulled nor pushed on the evidence of its absence; a vanished handle applies whatever the date; the engine filters no page by date and names every member a page carries. A `Remove` is derived from a tombstone the consumer staged and from nothing else.

#### Scenario: A message older than the scope
- GIVEN a bound member dated August and an undated one, both unlisted, under a scope since September
- WHEN the round's last page lands
- THEN the August member stays as it was, and the undated one is dropped `Deleted`

#### Scenario: A band round and an undated member
- GIVEN a coverage since September, a bound member dated August and an undated one, both unlisted, and a connector bound to no scope
- WHEN the band round widening to July lands its last page, in the run that opened it or in a later one resuming it
- THEN the August member is dropped `Deleted` and the undated one stays as it was

#### Scenario: An empty date on a resumed round
- GIVEN a bound member whose summary carries an empty `date`, unlisted by a round that an earlier run opened
- WHEN the resumed round's last page lands
- THEN the member is dropped `Deleted`, as it is by a round opened and closed in one run

### Requirement: A narrowed listing proves only what its enumeration lacks
A round whose last page states `narrowed` (`PimdirRemoteSnapshot::narrowed`, set by a connector on every page a date filter narrowed) SHALL find absent only a member in its scope whose handle the `enumerated` list that page hands lacks, whatever its `date`, and SHALL find none absent when that page hands no `enumerated`, closing as any round does and counting the based bindings in scope it did not list in `PimdirSyncReport::unlisted`; a member the enumeration holds is left as it stands, neither dropped nor pushed (pimdir SYNC §4, §5; STORAGE §10). The last page loads `PimdirLoadSelection::LastPage { narrowed: false, enumerated: None }`, every unstamped binding of the scope, so the empty-listing guard sees every stamp an earlier run left, and the engine filters the absences by the page's enumeration itself, for a round that page opens as for one opened before. A head and a delta prove no absence, whatever they state.

#### Scenario: A band narrowed by arrival and an old `Date` received late
- GIVEN a band `[2025-11-01, 2026-10-16)` narrowed by arrival, a message dated 1 January received in November that its pages miss and its enumeration holds, and one of the band the enumeration lacks
- WHEN the round's last page lands
- THEN the first stays as it was and the second is dropped `Deleted` (vectors/sync/160; a `Date` ahead of its arrival, vectors/sync/161; an enumeration lacking an undated member drops it, vectors/sync/47)

#### Scenario: A narrowed round handing no enumeration
- GIVEN an undated draft, a message dated 2035 and one dated 5 October, none listed by a round over `[2026-09-01, open)` narrowed by `receivedDateTime` with no enumeration
- WHEN the round's last page lands
- THEN all three stay as they were and the round closes (vectors/sync/107; resumed, tests/scoped_sync.rs `a_resumed_narrowed_round_handing_no_enumeration_drops_nothing`, which reports the three unlisted)

#### Scenario: A resumed narrowed round an earlier page named
- GIVEN a round an earlier run listed a member in and was interrupted, resumed with an empty narrowed last page whose enumeration holds that member and lacks another
- WHEN the last page lands
- THEN the round closes, the earlier stamp telling it named a member, and drops the member the enumeration lacks (tests/scoped_sync.rs `a_resumed_narrowed_round_drops_only_what_its_enumeration_lacks`)

### Requirement: A capped listing proves no absence
A round whose last page states `capped` SHALL find no member absent: it closes as any round does, drops only vanished handles, and counts the based bindings in scope it did not list in `PimdirSyncReport::unlisted`, as a narrowed round handing no enumeration does (pimdir SYNC §5, a MUST since sync-draft-15; vectors/sync/107 and 134 state the count, sync vector format 11).

#### Scenario: A folder under a size limit
- GIVEN a based binding a capped round's last page does not list
- WHEN the page lands
- THEN the binding stays, the item stays live, and the round closes (vectors/sync/134)

### Requirement: An edit over an unread base waits for it
A placement holding a body over a base naming a revision and no body (`PimdirPlacement::awaits_base`) SHALL derive no `Update`, nor the `Remove` a move's staged edit rides ahead of, until an upgrade reads that base (pimdir SYNC §5).

#### Scenario: An edit after a bodiless pull
- GIVEN a card whose base names `r2` and no body, holding a local edit
- WHEN a sync lists it still at `r2`
- THEN nothing is pushed and the rows stay as they were (vectors/sync/132)

### Requirement: A scope bounds mail only
`PimdirSyncOptions::scope` is unbounded by default. `PimdirSourceStore::sync` and `prepare_sync` SHALL refuse a bounded scope on a collection whose kind is not `message/rfc822`, naming the kind (`PimdirError::Scope`), and before it a scope one of whose bounds is not an instant in UTC at seconds precision (`2026-10-01T00:00:00Z`), naming the bound (`PimdirError::ScopeBound`, `scope-invalid`): the schema holds a bound in no other shape (STORAGE §13), and a `date` compares with it as text.

### Requirement: A resumed round lists its head first
A run resuming an open round SHALL first ask for the round's head when the connector lists heads (`PimdirRemote::heads`, `PimdirSyncParams::heads`). The head is a delta head from the round's checkpoint, or for a band round from the source's checkpoint, when the connector lists delta heads; else a band head from `round_started_at`, when it lists band heads; else none. It is checked against the run's scope and merged as a page before the last.

A delta head stamps its members and records its checkpoint as the round's (`SetRoundCursor` with no cursor). A band head stamps nothing and records nothing, the round's last page listing its band again. Neither derives an `Add`, infers an absence or moves the cursor. `HeadRejected` restarts the round over the run's scope, never a band, and `NoHead` resumes the round (pimdir SYNC §5, vectors/sync/62 to 69).

#### Scenario: An arrival during an open round
- GIVEN a round left open on checkpoint h1000 and cursor t1
- WHEN the next run's head lists a new member with checkpoint h1001, and the last page lands
- THEN the member is named and stamped, it survives the close, and the round closes on h1001

### Requirement: The superseded delete is held until the add is pushed

`PimdirLoaded::held` SHALL list the handles of the loaded tombstones `list_superseded_pending` names, which the client loads on every scope. The sync SHALL derive no `Remove` (and no ride-ahead `Update`) for such a tombstone and leave it pending; a remote edit over it still revives it. Once the superseding create is accepted, withdrawn or gone, the tombstone derives a plain `Remove` (SYNC §5).

#### Scenario: a refused push leaves the source in place
- GIVEN task t1 in tasks-a superseded by an add into tasks-b, both synced by one source
- WHEN tasks-a syncs, tasks-b syncs and its create is rejected, and tasks-a syncs again
- THEN no `Remove` of t1 is pushed and t1 stays on the server; once the create is accepted, the next sync of tasks-a pushes a plain `Remove` (tests/engine/supersedes.rs, vectors/sync 71 and 72)

### Requirement: A create keeping its identity names the member to move

`PimdirLoaded::superseded` SHALL map each loaded pending create whose item superseded one of its own identity elsewhere, bound by this source with a base, to that binding (`placement::PimdirSuperseded { collection, handle, if_match }`, `list_superseded_bindings`). The sync SHALL carry it on the create's `PimdirChangeKind::Add` as `supersedes`, outside the change key. A connector able to move members SHALL be free to deliver it by a move then a write of `object`, answering the moved member's handle; the superseded tombstone's delete that follows finds the member gone and is accepted (SYNC §3, §4).

#### Scenario: a filing moved on a server keeping one identity per account
- GIVEN msg-a in inbox, filed into archive with its identity kept, on a remote refusing an append whose identity another collection holds and moving superseded members
- WHEN archive syncs, then inbox
- THEN the member moves into archive under its handle, never in two places, and inbox's delete passes with nothing left (tests/engine/supersedes.rs, vectors/sync 73); without a move the create is refused and the source kept

### Requirement: A page that cannot be resumed past is refused
A round page (`complete`) that is neither `last` nor carries a cursor SHALL complete the sync with `PimdirListingError::Unresumable`, writing nothing of the page: read as the last, it would find absent every member the round has not listed (pimdir SYNC §4). What earlier pages landed stays, the round open. A last page carrying a cursor closes the round.

#### Scenario: A connector dropping its cursor
- GIVEN two synced bindings and a round page listing one of them with `last` false and no cursor
- WHEN the sync takes the page
- THEN it completes with `UnresumablePage` and writes nothing, the other binding kept (src/sync.rs `a_page_neither_last_nor_cursored_is_refused`)

### Requirement: An add accepted without a handle waits for its page
An `Add` answered `Accepted` with no assigned handle (an IMAP `APPEND` on a server without UIDPLUS) SHALL record the create delivered with a `PimdirWriteOp::DeliverPlacement` of its provisional handle: its binding gains a base naming nothing, its staged body and flags kept, no `Superseded` drop written, no `Created` reported, and no run pushes it again; the page naming the member lands it (pimdir SYNC §2, §4, vectors/sync/92). A create keyed by a key minted over another handle (`PimdirLinkId::is_landable` false), which no listing lands, stays pending instead.

#### Scenario: An APPEND answered with no UID
- GIVEN a pending create the remote accepts with no assigned handle
- WHEN the outcome is settled
- THEN the one write is its delivery and nothing is reported (src/sync.rs `an_add_accepted_without_a_handle_is_delivered`)

### Requirement: A delivered create waits for its arrival
An accepted `Remove` carrying `to` whose outcome states it relocated the member (`PimdirPushResult::relocated`) SHALL deliver the create the destination names, a `DeliverPlacement` of its collection and provisional handle in the write recording the outcome, when a listing can land it (pimdir SYNC §4, vectors/sync/20); one the connector carried out as a delete, the target already holding the identity, SHALL leave it pending (vectors/sync/140). A delivered create, `PimdirPlacement::delivered` (based under a provisional handle), SHALL be no merge candidate while no page lists its member: it derives no `Add`, `SetFlags`, `Update` nor `Remove`, is never dropped, never found absent nor counted by a round (its handle left out of the absences and of the mass-absence count, `list_unstamped_bindings`), and no upgrade fetches its handle. The page naming its member SHALL land it as a pending create lands, a tombstone keeping its status and destination, and the run pushes against the listed handle what it owes (pimdir SYNC §5, §6, vectors/sync/136 to 138). A delivered create SHALL wait whatever a round lists, counted in `PimdirSyncReport::waiting` on every delta or last page holding it (pimdir SYNC §5, vectors/sync/139). A delivered create stays the destination of a tombstone of its identity (`destination_for_link`), so an owner recording the delivery before the relocation leaves keeps the tombstone relocating. A rekey SHALL carry it onto the member resolving to its link id, and leave it untouched and uncounted otherwise (pimdir SYNC §8).

The client SHALL fold a `DeliverPlacement` into the collection's hub in the batch's order, basing the binding only while it holds none (`PimdirHub::absorb`), so an earlier upsert of the same binding never undoes it and a create landed or withdrawn since is left alone.

### Requirement: A relocation names the member it made
An accepted `Remove` that relocated and whose outcome states the handle its member now has in `to` (`PimdirPushResult::assigned`, an IMAP `COPYUID`) SHALL land the destination's create on that handle in the write recording the outcome, pending or delivered and whatever its key, as a `PimdirWriteOp::LandPlacement` of the destination's collection, the provisional handle, the stated handle, the flags the member carries (the removed member's base, `Unknown` without one) and the outcome's revision (pimdir SYNC §4, STORAGE §14). It is never left delivered for a listing, so the target's next listing meets a based binding of this source and mints another member stating the hint apart, never landing on it (pimdir SYNC §6). The landing reports no event. Without a stated handle the delivered path above stands.

The client SHALL fold a `LandPlacement` into the destination's hub in the batch's order (`PimdirHub::absorb`): a binding under the provisional handle holding no base, or one naming nothing, moves to the stated handle, its base the flags the op carries, the item's body and the revision, its `shared_object` the item's body, so a flag set staged on the create and not pushed yet stays owed; the provisional handle is licensed to move as a `Superseded` drop licenses it, the diff deleting the old binding row and inserting the new. A stated handle the source already binds in the collection SHALL record the create delivered instead, and a binding holding a base naming anything is left as it is.

#### Scenario: A move into a mailbox holding another message of its Message-ID
- GIVEN a tombstone in INBOX relocating into Archive, whose create waits under its provisional handle while another message stating the same Message-ID sits unlisted in Archive under 1
- WHEN the relocation is accepted stating 2
- THEN the Archive create is bound under 2, its base the flags the member carried and the staged body (vectors/sync/196), and the next Archive round mints 1 apart (vectors/sync/197)

#### Scenario: A flag set staged before a move that states its member
- GIVEN a message in INBOX the server holds `\Flagged`, a frontend having set `\Seen $Important` and then moved it into Archive
- WHEN the relocation is accepted stating its handle in Archive
- THEN the Archive create lands with its base `\Flagged`, owing the staged set, which the next Archive run pushes rather than pulls back over (vectors/sync/214; tests/engine/membership.rs `a_flag_set_staged_before_a_stated_relocation_is_pushed`)

#### Scenario: A stated handle already bound
- tests/relocation_landing.rs `a_landing_on_a_bound_handle_delivers_instead`; a pending and a delivered create landing: `a_relocation_stating_its_handle_lands_a_pending_create`, `a_relocation_stating_its_handle_lands_a_delivered_create`.

#### Scenario: A move staged on a delivered create
- GIVEN a delivered tombstone in Trash whose destination is a pending create in INBOX
- WHEN a delta names its member under 7
- THEN the relocation is pushed against 7, the Trash row goes and the INBOX create is delivered (vectors/sync/137, src/sync.rs `a_landed_delivered_tombstone_pushes_its_remove`)

#### Scenario: Nothing derives before the arrival
- GIVEN a delivered create holding a staged flag, and a delivered tombstone
- WHEN a delta or a round lists neither
- THEN nothing is pushed, dropped or found absent (vectors/sync/136, src/sync.rs `a_delivered_tombstone_waits_for_its_arrival`)

### Requirement: Another message under a held Message-ID is minted apart
A message SHALL agree with any row holding its key, a pending create of this source, a live item other sources or none bind, a tombstone or a retained row, before it is landed, joined or revived: on `subject`, `date` and `sender`, byte for byte, `NULL` matching `NULL`, and with a retained row on `size` too where both state one (`summary::same_message`, `same_retained_message`). One disagreeing SHALL be keyed by the identity minted over its handle, minted again over a held key, never joined, landed nor revived (pimdir STORAGE §9, SYNC §6, vectors/sync/93, 109, 110, 111). An `Add` over a disagreeing tombstone or retained row is minted, over a live one still refused; a `Copy` or a `Move` is minted; a create staged under its key's provisional handle moves to the minted key's. The page's own naming applies it to a pending create it would land; the write applies it to every upsert naming a new handle of a mail collection whichever step named it, against the rows the batch's load reads and the retained row under the key, since a step names its members against this source's holders alone where its load shows no other (pimdir SYNC §10, STORAGE §14).

#### Scenario: Another message reusing the identifier
- GIVEN source a holding `basic-1@example.org`, the stand-up notes
- WHEN source b writes a member under that key whose summary names another subject and sender
- THEN b's member is keyed `dup:basic-1@example.org#77` and a's item is left as it was; the same message served by b joins a's item (tests/another_message.rs)

#### Scenario: A retained message under its identifier
- GIVEN `basic-1@example.org` retained with its body, 299 octets
- WHEN a round lists a member under that key naming another subject, or the same one at 4096 octets, or an `Add` stages another message under it
- THEN the member is keyed `dup:basic-1@example.org#<handle>`, the create `dup:basic-1@example.org#\u{1}basic-1@example.org` under its own provisional handle, and the retained row stays in the trash as it was (vectors/sync/109, 110; tests/another_message.rs `an_add_of_another_message_over_a_retained_one_is_minted_apart`)

### Requirement: A body is verified before it is pushed
Before a chunk is pushed, the sync SHALL ask `PimdirBodyVerify` for every body its changes upload (an `Add` holding no origin, an `Update`), answered by the bodies whose blob reads whole and hashes to its name (`PimdirSourceStore::verify`, pimdir STORAGE §7). A change whose body is missing or corrupt SHALL be withheld, its placement left as the merge wrote it, and counted in `PimdirSyncReport::unreadable` (vectors/sync/94); the owner answering the verification moves a body failing its name into quarantine/ (store.md).

### Requirement: An event follows its commit
A sync SHALL report an event only once the write recording it has been answered, and every event of an answered write (pimdir SYNC §5): the events derived for a batch wait in the coroutine and move to the report when the write is answered, so a run whose write fails reports nothing of it.

#### Scenario: A write never answered
- GIVEN a page naming a new member
- WHEN the run yields the write and it is not answered
- THEN the report carries no event, and `Added` once it is (src/sync.rs `an_event_waits_for_the_write_recording_it`)

### Requirement: A carried body equal to the edit settles it
A member listed at a revision past the base and carrying the very body the placement's local edit holds SHALL settle as the push whose record was lost: the base adopts the revision and that body, nothing conflicts and nothing is pushed (pimdir SYNC §5; sync-audit S13).

#### Scenario: A lost push record
- GIVEN a local edit `h2` over `h1@r1` and a listing at `r2` carrying `h2`
- WHEN the collection is synced
- THEN the placement is `Clean` at `h2@r2` with no conflict (src/sync.rs `a_carried_body_equal_to_the_edit_settles_it`)

### Requirement: The flag axis with no base merges the union
A placement present on both sides with no base SHALL merge its flags as the union of the two known sets, no side being known to have removed anything, pushing what its server lacks (pimdir SYNC §5; sync-audit S15); one whose flags agree is left alone.

#### Scenario: A base-less placement on both sides
- GIVEN a placement with no base holding `flagged` and its member listing `seen`
- WHEN the collection is synced
- THEN both flags are kept and `flagged` is pushed as an addition (src/sync.rs `no_base_merges_the_union_of_both_sets`)

### Requirement: A flag push names what it adds and removes
`PimdirChangeKind::SetFlags { handle, add, remove }` SHALL carry two known sets in place of a replacement set, so a flag the server changed after the listing survives the push (pimdir SYNC §4, vectors/sync/02, 03, 09, 26, 27, 42). The engine SHALL derive both from the flag merge against the set the source holds, the one the run listed, else the base: `add` what the merge carries and that set lacks, `remove` what that set carries and the merge lacks; a placement whose merged flags are unknown pushes none, and one deriving two empty sets pushes nothing. A connector SHALL apply both as deltas (an IMAP `STORE +FLAGS` and `-FLAGS`, a JMAP keyword patch), never as a replacement. The change key's `set-flags` fields are `add` then `remove`, each a known flag set.

#### Scenario: A local addition beside a server's own flags
- GIVEN a placement adding `\Flagged` to a member the server lists with `\Seen`
- WHEN the collection is synced
- THEN the push adds `\Flagged` and removes nothing, keyed `892471aec94fc225` (vectors/sync/02, src/change.rs `the_derivation_reproduces_the_vectors_keys`)

### Requirement: A mass absence parks the round
A round's last page finding absent more than half of the based bindings of the source in the round's scope, counted as the deletes are, SHALL NOT close the round when those bindings number at least 20 (`PimdirParked::MASS_ABSENCE`), unless the run carries `PimdirSyncOptions::accept_absences` (pimdir SYNC §5, vectors/sync/77, 78). It drops nothing and writes no `CloseRound`: the page lands as a page before the last, its members named and stamped, its checkpoint recorded with no cursor, and `PimdirSyncReport::parked` carries the absent and the bound counts. A round that held a cursor is drawn anew in that write, so the next run lists it from its first page and decides again, and the write lands again the checkpoint the round held, the one an earlier page of the same run or of an earlier run carried, so a park keeps it whichever run opened the round (vectors/sync/234, which failed before 2026-11-25: a round of two pages opened and parked in one run left `round_checkpoint` `NULL`, the same cut after its first page and run again left the first page's). `accept_absences` is per run and never stored.

### Requirement: An empty listing parks
A round that named no member, none of its pages nor heads listing one in this run nor an earlier run's page stamping a binding with its id, SHALL NOT close while it finds absent any based binding of its source, whatever their number, unless the run carries `accept_absences`: it parks as a mass absence does, reported in `PimdirSyncReport::parked` with the absent and the bound counts (pimdir SYNC §5, vectors/sync/106). A listing naming nothing is an emptied collection or a failing connector alike, and only the caller can tell them apart. Whether an earlier run's page named a member is read from the store: a based binding in the round's scope, whose absence its listing could prove, that the store does not answer unstamped. `PimdirParked::guard(absent, bound, named, accepted)` decides both parks.

#### Scenario: Nineteen cards and an empty answer
- GIVEN an address book of 19 based cards
- WHEN a round's one page lists nothing
- THEN nothing is dropped, the page lands with its checkpoint and no cursor, and the run reports 19 absent of 19 (vectors/sync/106; resumed across runs, tests/scoped_sync.rs `a_resumed_round_naming_no_member_parks` and `a_resumed_round_an_earlier_page_named_closes_on_an_empty_last_page`)

### Requirement: A delta page is the last
A delta page (not `complete`) that is not `last` SHALL complete the sync with `PimdirListingError::Unresumable`, writing nothing of it: a delta is one page, always the last, and its checkpoint would claim the changes the pages it says follow list (pimdir SYNC §4; sync-audit S12).

#### Scenario: A paged delta
- GIVEN a delta page with `last` false, a cursor and a checkpoint
- WHEN the sync takes it
- THEN it completes with `UnresumablePage` and lands no checkpoint (src/sync.rs `a_delta_page_not_last_is_refused`)

### Requirement: A restated identity keeps the local edit of the old one
A mutable handle stating another identity under itself retires the old binding (SYNC §5); a local edit the remote never saw beats that delete, so the engine SHALL re-stage the old placement as a pending create under the provisional handle its key derives, licensed by a `Superseded` drop of the handle, before the handle names the new identity, as it re-stages a vanished member holding one.

#### Scenario: An edited item whose handle now names another
- tests/engine/sync_audit.rs `a_restated_identity_keeps_the_local_edit_of_the_old_one` (failed before the change: the local body was dropped with the old binding)

### Requirement: The report says what a run left pending
`PimdirSyncReport::unanswered` SHALL count the pushes the connector reported no outcome for, each left pending as a rejected one is; `rejected_creates` SHALL name, by provisional handle, the pending creates the remote rejected in the run, also counted in `rejected`, each pushed again by the next run; a create its server refuses for good is answered `Refused` by a connector that can tell, which holds it and reports it every run (above). A run returns once its listing's last page landed, so a round it opened or resumed is closed when it returns Ok, unless `parked` says it parked it. The event vocabulary is the vectors': `Refused` is its one addition, at format 7.

#### Scenario: An unanswered push and a refused create
- tests/engine/sync_audit.rs `an_unanswered_push_is_counted`, `a_rejected_create_is_reported_on_every_run` (both failed before the change: nothing counted, nothing named)

### Requirement: An unread arrival landing a create conflicts
A mutable member listed at a revision with no body that lands a pending create holding a body SHALL leave the binding conflicted at the listed revision with no `conflict_object`, its base at that revision naming no body, whatever the source's policy (SYNC §6): nothing has read what the server holds at that revision. The page SHALL report `Conflicted` beside the landing's `Created` and push nothing for it. An upgrade landing a create from a fetch carrying no body SHALL do the same; one carrying a body other than the staged one SHALL record it as the divergence's `conflict_object`, the base at the fetched revision naming no body. The upgrade fetching the body of such a binding clears the conflict when it equals the staged one, the add whose record was lost having landed.

#### Scenario: The vectors
- vectors/sync 97 (the landing under `prefer-local`) and 98 (the upgrade fetching the staged body clears), tests/vectors_sync.rs
- src/upgrade.rs `an_unread_fetch_landing_a_mutable_create_conflicts`, `a_fetched_body_other_than_the_create_conflicts`

### Requirement: No policy settles against an unread body
A divergence where either body is unread SHALL be recorded as `Manual` records one, whatever the policy (pimdir SYNC §5, §6, §9). On the content axis, `PreferLocal` meeting a member that carries no body marks the binding conflicted at the observed revision with no `conflict_object`, reports `Conflicted` and pushes nothing; the upgrade fetching that body settles it by the source's policy ([upgrade](upgrade.md)). Between sources, the write records an unread divergence on the item whatever the collection's `conflict`; the upgrade reading the incoming body settles it by that policy, and the fill reading the item's own settles a `prefer-` one ([hub](hub.md)). `PreferRemote`'s pull of an unread body is unchanged: it writes nothing to the remote and keeps the local edit.

#### Scenario: A server edit nobody read
- GIVEN a local edit `c2` over `c1` at `r1`, and a listing at `r2` carrying no body, under `prefer-local`
- WHEN the collection is synced
- THEN the binding is conflicted at `r2` with no `conflict_object`, `Conflicted` is reported and nothing is pushed (vectors/sync/15; src/sync.rs `prefer_local_over_an_unread_body_records_the_conflict`)

### Requirement: PreferLocal keeps the body it pushes over
Before `PreferLocal` pushes over a body a member carried, the engine SHALL keep that body as a retained item, reported `Overruled`, in a write committed before the push (pimdir SYNC §5, §9): the binding is recorded conflicted with the member's body as its `conflict_object`, an `Overrule` keeps it as an overruling edit keeps a diverging body, and the placement is upserted with its base on that body at the observed revision, the conflict cleared; the merge hands this write over before any push chunk, and the local body is then pushed as an `Update` gated on that revision. A push rejected, interrupted or replayed finds the body kept and the base moved, so the next run pushes again gated on the same revision and keeps nothing twice; one that landed unrecorded is read back as a carried body equal to the edit. The flag axis merges on the placement the keep wrote.

#### Scenario: The member carries the server body
- GIVEN a local edit `c2` over `c1` at `r1`, and a listing at `r2` carrying `c3`, under `prefer-local`
- WHEN the collection is synced
- THEN `c3` is a retained item under `dup:<link>#a.vcf`, reported `Overruled`, `c2` is pushed gated on `r2` and, accepted at `r3`, becomes the base (vectors/sync/117; src/sync.rs `prefer_local_keeps_the_body_it_overwrites`, `a_rejected_prefer_local_push_keeps_its_body_once`)

### Requirement: The sync vectors run at format 3
tests/vectors_sync.rs SHALL run every case of the vendored spec/vectors/sync/ at the format SYNC §11 describes, `v` 10 (an `Add` stating a `link_id` passes it; a run's `keep-local` policy passed as `PimdirConflictPolicy::KeepLocal`; an `Abandon` mutation is passed as `PimdirMutation::Abandon` over the handle its `seq` resolves to, an `Abandoned` event compared by its provisional handle), refusing a case stating another version rather than reading its fields under another meaning: an `Edit`'s `resolves`, a list of object labels, is passed as `PimdirMutation::Edit::resolves`, and an `objects` table a case states under `expect.store` is compared as the row and the file the run leaves under each name, `blob` false a missing file, `corrupt` true bytes failing the name, neither bytes hashing to it (vectors/README.md). A `references` table a case states under `store` is seeded through the canonical `add_reference`, which answers no row for an end the store states no item of (vector 158 is the first to state one). The 159 cases at pimdir e443a65 pass, none on tests/pending_vectors.txt: 155 and 156 (a `Move` meeting a conflict is refused, [mutate](mutate.md)), 157 (an `Abandon` beside another source leaves it the delete, which passed as the crate stood), 158 (a body under another message's key records no stand-in, [store](store.md)) and 159 (a rekey from a capped listing parks on any absence, [rekey](rekey.md)) are those of sync-draft-11.

#### Scenario: A refused resolution and a failing held name
- vectors/sync/124 to 129 (an `Edit` settling a conflict its `resolves` does not name, or stating it over none, fails with the rows unchanged) and 130 (a fetch meeting a file failing its name under it sets the file aside and lands, `expect.store.objects` stating `c2` sound)

### Requirement: A run names the creates it left waiting
`PimdirSyncReport::waiting` SHALL list, once each, the creates of the source the run pushed no add for and landed on no member, each a `PimdirWaiting { handle, reason }`: `OutOfScope` for a pending create whose date the run's scope does not hold, `Delivered` for a delivered create waiting for the page naming its member (pimdir SYNC §2, §5), and `Undeliverable` for a pending create holding neither a body to upload nor an origin to copy from, which no add delivers and nothing counted before. `PimdirWaitReason` is non-exhaustive. Before 2026-11-13 the field was a bare count mixing the first two.

#### Scenario: Each reason
- src/sync.rs `an_out_of_scope_create_waits`, `a_round_landing_no_delivered_create_keeps_it_waiting`, `a_create_holding_neither_body_nor_origin_is_reported_undeliverable`

### Requirement: An offered create is landed with the union of its flags
A member landing a `Created` placement the store offers this source (an item it does not bind yet, `PimdirLoaded::offered`) SHALL be landed with the union of the placement's flags and the member's, neither side holding a base to have removed one against (SYNC §5); a pending create of this source keeps its staged flags as before. Such a member joins the item (SYNC §6): it SHALL be reported `Added`, never `Created`, and a body it carries SHALL be its own, its base and its summary, the write folding it into the item by the collection's policy (SYNC §9), never the source's both-changed case (vectors/sync/184, 185, both failing before it). A mutable member carrying none holds no body: the write records the item's conflict, the source counting as changed since it bound none of the item, whatever the policy, until the upgrade reads it (pimdir SYNC §9, vector 187, failing before it).

#### Scenario: A first pairing ends alike whatever the page
- GIVEN two mail sources holding one message, one with `\Seen` and the other without, either way round
- WHEN the second source lists it on the first page of a round of two, or on the last
- THEN both servers end with `\Seen` (tests/engine/join_immutable.rs `a_first_pairing_ends_alike_whatever_the_page`)

#### Scenario: A card joining with another body
- GIVEN a card source a holds at `c1`, the collection under `prefer-incoming`
- WHEN source b, binding none of it, lists it carrying `c2`
- THEN the item takes `c2`, `c1` is a retained item over b's handle, and the run reports `Added`, `ContentChanged` and `Overruled` (vectors/sync/185)
- tests/engine/hub.rs `a_joining_body_is_the_items_conflict_rather_than_overwritten`, `a_joining_body_follows_the_collections_policy_not_the_sources`, `a_joining_body_prefer_existing_refuses_is_kept_and_pushed_over`

### Requirement: A change is derived before its write folds it
The merge SHALL derive each candidate's change from its placement and its member before the write folds the candidate into the item (pimdir SYNC §5, §9, sync-draft-15): what the fold leaves the binding owing, the item's body a collection's policy kept over the member's, is pushed by the source's next run, never by the run that pulled.

#### Scenario: Prefer-existing keeps the item's body
- GIVEN a card another source changed to `c3`, the collection under `prefer-existing`
- WHEN source b's `PreferRemote` pulls `c2`
- THEN the item keeps `c3`, `c2` is kept and reported `Overruled`, b's base is `c2` and nothing is pushed this run (vectors/sync/182)

### Requirement: Propagation owed meets a server edit as the collection's divergence
A both-changed placement listed in `PimdirLoaded::folded` (its item holds a body another source folded in since the binding last agreed with it) SHALL be pulled whatever the source's policy, `KeepLocal` aside, the write settling the divergence by the collection's policy (pimdir SYNC §5, §9; vectors/sync/192, 193). An item under a `hash:` key SHALL be offered to no other source (vectors/sync/191), and a body a policy keeps SHALL be retained under the summary and sort key its own bytes give (vectors/sync/117).

### Requirement: A kept local edit keeps its summary
A listing naming a member at its base revision SHALL refresh the summary and sort key of its placement only when the placement holds no local edit of a mutable kind (`staged_edit`): the listing describes the server's body, and a placement whose local body the run keeps, pushed or still pending, keeps that body's summary (SYNC §5). A rekey carrying such an edit the remote did not edit keeps its summary and sort key the same way.

#### Scenario: A renamed contact
- GIVEN a synced card edited offline, its edit stating its own summary and sort key
- WHEN a full round lists the member at the unchanged revision, with push off or on, or the server renumbers and the collection is rekeyed
- THEN the placement keeps the edit's summary and sort key (tests/engine/summary_kept.rs)
