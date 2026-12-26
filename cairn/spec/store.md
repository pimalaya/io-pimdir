---
cairn: spec
capability: store
status: current
---

# Store

A pimdir store is a SQLite index (`pimdir.db`, its columns typed by `CHECK
(typeof(…))`, schema version in `user_version`, format version in
`store_meta.format_version`) plus a content-addressed blob directory: the storage part of the
pimdir standard, whose schema it inlines verbatim, its tables and columns the
contract, read and written through the crate's own statements (spec/queries/storage/,
[spec-fidelity](spec-fidelity.md)). It services the
engine's seam (`load` / `lookup_objects` / `write`) for one source (see [seam](seam.md)).

### Requirement: A write batch is one transaction
`write` SHALL apply its `PimdirWriteOp` batch as a single SQLite transaction:
object bytes are written to the blob file (temp → fsync → rename) before the row
that references them; placement upserts/drops fold into the collection's hub and
are saved **by diffing the loaded hub against the absorbed one, touching only the
items and bindings that changed** (never a whole-collection delete-and-reinsert);
**object refcounts are maintained incrementally, applying only the per-hash
difference between the hub's object references before and after the batch** (never
a global recompute). The batch reclaims nothing: see the collector below. An
item the batch leaves held by no source is **retained, not deleted**, and keeps
its object references pinned. The
incremental refcount is cross-collection correct: a batch adjusts a hash's count
by this collection's change alone, leaving other collections' references counted.
The write SHALL be O(changed rows), not O(collection size), so an incremental
sync that changed a handful of items does not rewrite the whole mailbox.
A crash SHALL leave at worst an orphan blob, never a row without its body.
The transaction SHALL begin with `BEGIN IMMEDIATE`, taking the store's single
writer lock (STORAGE §8) up front: under WAL readers never block, concurrent writers
serialise on the busy timeout, and a writer that cannot acquire the lock within it
SHALL fail with a clear `PimdirError::Busy` rather than a raw SQL error or a
failure deep inside the batch. The busy timeout SHALL be generous enough (30s) to
let a single process fan work across several same-source handles, one per worker,
to overlap network while the writes serialise, without a burst of large writes
tripping `Busy`. Which process writes is not left to a convention: see the
advisory lock below.

### Requirement: One owner, enforced, and failing fast
A store SHALL have at most one owner process at a time, and every owning handle
SHALL take an exclusive advisory lock on the store directory (STORAGE §8) for its
lifetime. The lock lives on the open file description, so the kernel releases it
when the process dies: a crashed owner leaves a lock file that locks nothing, and
no stale-lock recovery is needed or offered. A release SHALL unlock the
description before closing it: a child forked by another thread holds a copy of
it until its `exec`, and a close alone would leave the store locked that while,
a reopen in the same process reporting it `Owned`.

An owner that cannot take the lock SHALL fail immediately with
`PimdirError::Owned`, naming the store. A lock that fails for any other reason
than another holder SHALL be `PimdirError::Io`, never `Owned`, `Staging` or
`Busy`. It SHALL NOT wait: a daemon syncing a
large mailbox holds its transaction long enough that a bounded wait is neither a
wait nor a failure, just a stall with no signal, and retrial policy (retry, back
off, queue the intent, tell the user) belongs to the program on top.

The rule is about processes, so several handles of one process SHALL share one
lock: opening one handle per source, or one per account, is one owner. A
read-only handle SHALL take no lock, and any number of readers MAY run against a
store an owner holds.

A producer is not an owner. It SHALL take a *shared* lock on the store directory
for its handle's lifetime, so several producers run at once and none of them
keeps the owner out. What that lock delimits is the window a collector must not
run inside: a body is written to the blob tree before the queue row that pins it,
and between the two it is a file nothing references.

`PRAGMA busy_timeout` and `PimdirError::Busy` are unchanged by this: owners and
producers still contend at the SQLite layer, and that contention is worth waiting
out.

### Requirement: Blobs are content-addressed and sharded
An object's bytes SHALL live at `objects/<hash[0:2]>/<hash>`, one shard level (STORAGE §5), immutable once written, so an identical body delivered twice is stored once. `PimdirBlobs` reads a blob independently of the SQLite connection, so a body can be read while the store is mutably borrowed to service a sync. It SHALL be read-only: `get`, `verified`, `reader`, `path`, `scan`, `quarantined` and the hash, with no writer, so a handle that holds no lock (a reader's, or one opened from a path) cannot put a body in the tree.

`get` SHALL read the body whole through one descriptor and check it against its name (STORAGE §7): a file that does not hash to its name answers `None`, the state of a missing one, so no parser, index, gate or drain is handed corrupt content. `verified` SHALL answer the open file already read whole through that descriptor and checked, then rewound, what serves a range of a body or copies it out: the check covers every read through it while it stays open, and nothing is recorded. `reader` SHALL answer a `PimdirBlobReader` hashing what it streams and failing the read that reaches the length the file stated, or its end, with `ErrorKind::InvalidData` when the bytes do not hash to the name, so a streamed upload fails before its consumer commits; its `metadata` and `len` size the body first. A read of part of a body through `reader` is not verified.

Every read of a body SHALL verify it before it is served, parsed, indexed, pushed, copied or used to perform an intent: the reader's, the search index's and the capability gate's through `get`; the drain's derivation through `get`, a body failing its name failing the row (below); the attachment walk through `reader`, read past where the walk stops to the end before anything walked off it is recorded (tests/attachments.rs `a_body_failing_its_name_past_the_walk_stands_for_nothing`); the verification before a push, the upgrade's verification of the bodies it holds and the dedup lookup through `PimdirStore::check_body`, which moves one failing into quarantine/; `pimdir item export` and `pimdir export` through `verified`, a body failing its name served as missing (tests/blob_store.rs `an_export_serves_no_byte_of_a_corrupt_body`).

A body SHALL be written only through `PimdirBlobStage`, which a producer (`PimdirProducer::stage_body`, `blob_writer`) or an owner (`PimdirStore::blob_stage`) hands out and which holds that handle's lock for as long as it lives: a producer's shared staging lock, an owner's owner lock (STORAGE §8). A body written through it is therefore never in the window a collector runs in.

#### Scenario: One shard level
- GIVEN a body staged in a fresh store
- WHEN its path is asked
- THEN it sits at objects/, its name's first two characters, then its name, and every vectors/objects.json path agrees (tests/blob_store.rs `a_body_lives_one_shard_level_down`, tests/objects.rs)

### Requirement: A body's name is checked before it becomes a path
A hash SHALL be 52 characters of `a-z2-7` (`PimdirHash::is_name`) before any path is built from it, whatever it was read from: `PimdirBlobs` builds every path it opens, writes or moves through one check, refusing a malformed name as `ErrorKind::InvalidInput`, and the collector reads a directory entry as a body only under a well-formed name. `PimdirHash` holds the value as read, the engine and its tests naming bodies by any string, so the check lives where a name becomes a path (STORAGE §5).

No symbolic link SHALL be followed under objects/: on Unix a body is opened by `openat` of its shard with `O_DIRECTORY | O_NOFOLLOW`, then of its name with `O_NOFOLLOW` relative to it (rustix); elsewhere each is read by `lstat` before the open. A link, or anything else that is no regular file, where a shard or a body belongs holds no body: every read answers it as missing, a write refuses a shard that is no directory, and the owner moves it into quarantine/ as it moves a body failing its name.

#### Scenario: A malformed name
- GIVEN `../x`, an upper-case, a short, a long and a `1`-bearing name, and one that walked out of objects/ under the two-level layout
- WHEN a path, a whole read, a stream or a verified open is asked for it
- THEN each is refused as `InvalidInput` before a path is built (tests/blob_store.rs `a_malformed_name_is_refused_before_a_path_is_built`)

#### Scenario: A link as a blob or a shard
- GIVEN a link where a body belongs, or where its shard belongs, naming the body's very bytes elsewhere
- WHEN the owner, a reader and a stream read it
- THEN each answers no body, no write lands through the shard link, and the owner moves the link into quarantine/, its target untouched (tests/blob_store.rs `a_link_as_a_blob_is_not_followed`, `a_link_as_a_shard_is_not_followed`)

### Requirement: A blob write never replaces a file
A blob SHALL move onto its name by a move that fails when the name exists, `PimdirBlobMove` (STORAGE §5): the temporary is `fsync`ed, then renamed by `renameat2` with `RENAME_NOREPLACE` on Linux and Android (`renameatx_np` with `RENAME_EXCL` on Apple); where that rename is unavailable or refused (`ENOSYS`, `EINVAL`, `EOPNOTSUPP`, `EPERM`, or `renameat2` false, Android before API 30), linked to the final name (`link(2)`, `CreateHardLinkW` on Windows) then unlinked; where the link is denied or unsupported on Unix (an Android app under SELinux), an exclusive create and copy (`O_CREAT | O_EXCL`, `0600`, synced, the temporary then unlinked), filing again a name moved away while it copied, at most three times. `PimdirBlobMove` is public, so an app writing bodies itself moves them by the same code. When the name exists, whatever holds it is never replaced in place; any other failure fails the write. The shard is made sure of first, so no name is looked up through a link where a shard belongs. A body streamed through `PimdirBlobWriter` is written the same way, from a temporary in objects/ (STORAGE §5).

### Requirement: A name held is verified
A write finding its final name held, by the move failing or by the write skipping a body whose name it finds, SHALL verify the file there against its name before it keeps it (STORAGE §5, §7): one hashing to it is kept and the temporary unlinked; one failing it, part of a body a crashed exclusive create and copy left, other bytes or a link, is never kept in place of the bytes in hand. An owner's write (`PimdirSourceStore::write` staging its batch's bodies, `PimdirStore::put_item`, a `PimdirBlobStage` an owner handed out) SHALL move it into quarantine/ as `PimdirStore::quarantine` does, under the staging lock taken exclusively and the process's own writer lock, verified again under them, then write again, once per name; `PimdirSourceStore::write`, `PimdirStore::put_item` and an owner's `PimdirBlobStage::stage_body` release their share of the writer lock for the move. A producer's write (`stage_body`, a `blob_writer` commit, an enqueue carrying its body) SHALL fail as `PimdirError::Io` (`InvalidData`) naming the name, enqueueing nothing, its bytes staying with its caller until the owner frees the name; so SHALL an owner's whose move a producer holding the staging lock prevents. A producer's enqueue naming a body it did not stage is a write skipping its body: it verifies the file under the staging lock first ("Producers append, only the owner pops"). A write skipping a body already held reads it whole once, which is why the write of a batch's bodies happens once, before its transaction, and `write::apply` does not write them again.

#### Scenario: A name already held
- GIVEN a dangling link holding a body's name
- WHEN the owner stages the body whole and streams it
- THEN neither writes through the link, each moves it into quarantine/ and lands the body, and no temporary is left (tests/blob_store.rs `a_write_never_replaces_what_holds_the_name`)

#### Scenario: A producer meets a failing file
- GIVEN part of a body under its name
- WHEN a producer stages it, streams it and enqueues it with its body
- THEN each fails naming it, nothing is enqueued and nothing moved; the owner's next write sets the file aside and lands the body (tests/blob_store.rs `a_producer_meeting_a_failing_held_name_fails_its_write`)

#### Scenario: A fetch meets a failing file
- vectors/sync/130 through tests/vectors_sync.rs, which compares `expect.store.objects`

### Requirement: A body failing its name is quarantined
A body failing its name SHALL read as missing to everyone. `PimdirStore::quarantine` SHALL move it, or a link where it or its shard belongs, into quarantine/ (beside objects/, created by the first move) under its name, a period and a suffix unique to the move (process id, counter, time), never replacing a quarantined file and never unlinking it, after checking it again under the staging lock taken exclusively and the process's own writer lock, as the collector holds them; a producer holding the staging lock leaves the move to the next read. The owner moves on its reads outside a write transaction: the drain after rolling back a row whose body failed, the verification before a push, the upgrade's verification and the dedup lookup. A reader or a producer moves nothing. Nothing reads quarantine/ as bodies, the collector never walks it, and `pimdir check` lists it (STORAGE §3, §7). Only the user empties it: `PimdirStore::empty_quarantine` (`pimdir quarantine empty`) SHALL unlink every file and link in it, leaving anything else, under the staging lock taken exclusively and the process's own writer lock, a producer holding the staging lock refusing it as `PimdirError::Staging`.

A `Full` item holding such a body SHALL be fetched again: a `Full` upgrade asks `PimdirBodyVerify` for the bodies its requested placements hold at `Full` as their source last agreed on them, and refetches those answered missing (upgrade.md). An `add` or an `update` carrying one is retried, then parked (below).

#### Scenario: The owner moves, a reader does not
- GIVEN a queued `add` whose body was corrupted on disk
- WHEN a reader and a producer read it, then the owner drains
- THEN only the drain moves it, into quarantine/ under its name and a suffix with its bytes as they were; the collector leaves quarantine/ alone, a second corruption lands beside the first, and the next write of the body lets the retried add apply (tests/blob_store.rs `the_owner_quarantines_a_corrupt_body_and_a_reader_does_not`)

#### Scenario: A push's verification
- GIVEN a sound body and a corrupt one
- WHEN the owner verifies both before a push
- THEN the sound one alone is answered and the corrupt one is in quarantine/ (tests/blob_store.rs `the_verification_before_a_push_quarantines_a_corrupt_body`)

#### Scenario: The user empties it
- GIVEN a quarantined body
- WHEN the user empties quarantine/ while a producer stages a body, then once it is done
- THEN the first is refused as `Staging` and unlinks nothing, the second unlinks the file and counts its bytes (tests/blob_store.rs `the_user_empties_quarantine_under_the_staging_lock`; tests/cli_erase.rs `the_quarantine_verb_empties_it`)

### Requirement: A handle names a source only where an operation acts as one
`PimdirStore::open(dir)` and `PimdirReader::open(dir)` SHALL take no source. The handle they return serves what an operation means for the store as a whole: every client read, retention and its purges, the queue rows a cancellation or an acknowledgement removes, and the collection generations. None of those consult a source, and none SHALL require one to be named.

`for_source(source)` SHALL yield the source-bound handle (`PimdirSourceStore`), which carries the seam (`load` / `lookup_objects` / `write`), the driver that runs the verbs against a `PimdirRemote`, and the queue drain: the operations that mean "as this side". It SHALL dereference to the source-less handle, so the store-wide surface stays reachable through it, and a caller that named no source SHALL NOT be able to reach the source-bound one. An empty source id, which the schema refuses on every row naming a source (`source != ''`), SHALL be refused there as `PimdirError::SourceEmpty` (code `source-empty`), before anything is written, never at the first write (tests/sourceless.rs `an_empty_source_is_refused`).

`PimdirSourceStore::register(collections)` SHALL record the source as syncing each collection given, in one owner write transaction under the writer lock (STORAGE §8, §15.6): each collection ensured (`ensure_collection`), a `sources` row with no checkpoint added where the source holds none (`load_checkpoint`, `upsert_checkpoint`), a row held kept with its checkpoint, answering how many rows it added. A source registered counts as syncing the collection from then on, its declarations holding before its first listing, and its next run lists the collection whole. It replaces the connection neverest opened for it (tests/sourceless.rs `a_source_registers_where_it_holds_no_row`).

No API SHALL invent a source name to satisfy a constructor. A store an operator reads, sweeps and purges therefore records no source, and `distinct_sources` on it stays empty.

### Requirement: Several sources share one store
A store MAY be opened as several source handles (`"left"`, `"right"`, …) over the
same files, each made by binding an open store to a source; each services the seam
for its own source, and the shared database is the multi-source hub. `load_hub`
reads a collection's whole hub (every source's bindings) for a consumer that
projects each side.

### Requirement: Collections declare a media type
A collection SHALL carry a `kind` (an IANA media type). `ensure_collection` sets
it, reading the row first and writing nothing when it already holds that
kind (`load_kind`), so the no-op sync of every folder begins no write; the lazy collection creation inside `write` uses `ON CONFLICT DO NOTHING` and
never clobbers a declared kind. This makes the store self-describing and lets one
store hold several item kinds.

`collection::media_type` SHALL be the one reading of a kind as a media type, the part before any `;` parameter, trimmed, the empty kind of an undeclared collection staying empty: every rule of the crate keyed on a kind (the role vocabulary, the summary a body derives, the immutability of mail, the index extraction) reads it so, and a consumer filtering collections by kind reads it there rather than restating it.

### Requirement: A collection records the account it belongs to
`collections` SHALL carry `account` (TEXT, nullable): an opaque owner-chosen id,
`NULL` in a single-account store. A partial index `collections_by_account ON
collections(account) WHERE account IS NOT NULL` SHALL back the by-account reads,
so a single-account store writes no account and pays for no index.

`collections.id` SHALL remain unique store-wide. An owner filing several
accounts in one store namespaces their collection ids; the column makes that
grouping queryable rather than replacing it. The store SHALL NOT interpret the
value: it is neither parsed, nor validated, nor matched against configuration.

`PimdirStore` and `PimdirProducer` SHALL each carry an optional account, `None`
by default and set by `for_account`, and SHALL bind it on every collection they
create, including the lazy `ENSURE_COLLECTION` inside the write seam and the
producer's enqueue transaction. A multi-account owner opens one handle per
account. This SHALL NOT change the single-owner rule: how many handles a process
holds is unrelated to how many processes may own a store.

`ENSURE_COLLECTION` and `SET_COLLECTION_KIND` SHALL bind `:account`, and neither
SHALL overwrite an existing one, so a collection cannot change account as a side
effect of a sync declaring its media type. Regrouping is the deliberate
`set_collection_account`, safe at any time because the account partitions no
identifier.

### Requirement: The account partitions no identifier
Link ids, hashes and `seq`s SHALL keep their store-wide meaning whatever account
a collection belongs to. The `seq` lookup SHALL remain unscoped: two placements
sharing a `link_id` share a `seq` whether or not they sit in the same account,
because the `seq` is the short form of the link id and the link id is equal.
Object deduplication SHALL likewise stay store-wide: one body reaching two
accounts is one object, refcounted per placement.

### Requirement: Multiplicity is reported, never resolved
The store SHALL expose where one identity or one body occurs across every
collection and account, and SHALL take no position on what that means:

- `link_placements(link_id)` returns each live placement of one link id with its
  collection, account, `seq`, object, flags and level.
- `object_placements(hash)` returns the same by body, with `link_id` in place of
  the object, pairing placements two servers gave different link ids.

Both SHALL exclude tombstones and retained rows, and SHALL order by account then
collection with the `NULL` account first. Merging, hiding or pairing placements
is the consumer's decision, and the store SHALL implement none of them: a mail
view lists every placement, a contact view may offer to merge them, and both
read the same rows.

### Requirement: A body may be ingested and emitted by streaming
The store SHALL be able to persist an object from a byte stream (`PimdirBlobWriter`, `Write`), computing its content hash incrementally under the store's algorithm, with the same temp, fsync, rename durability as a buffered write, so a large body is never held whole: `commit` answers the `PimdirObject` (hash and size) the bytes written name, so a body is never filed under a hash its caller computed apart. It SHALL expose a stored object as a readable stream for the same reason on the read side. The stream (`PimdirBlobReader`) SHALL verify the body as the bytes read reach the length the file stated when opened (`len`), and at the end of the file before it, failing the read with `InvalidData` on a mismatch, and SHALL fail a read of a byte past that length, so a consumer reading a known length is verified as one reading to the end (tests/store_rules.rs `a_streamed_body_read_to_its_length_is_verified`, which failed before: the read of exactly `len` corrupted bytes answered them).

### Requirement: A byteless object write indexes an already-stored blob
A `StoreObject` carrying no bytes, its blob already persisted by a streaming
fetch under its content-addressed path, SHALL record the object row and refcount
without writing bytes. Refcounting and garbage collection are unchanged.

### Requirement: The client read surface exposes accounts
`list_collections` SHALL return `account` alongside the existing columns.
`list_collections_by_account(account)` SHALL return one account's collections in
the same shape, matching with `IS` so binding `None` selects the collections of
a single-account store. `list_accounts` SHALL return the accounts owning at
least one collection.

Because the store learns an account only through its collections, `list_accounts`
is not a configured roster: an account with no collection does not appear, and a
consumer needing the full roster reads it from its own configuration. The store
records which account a collection belongs to and nothing else about it: no
credentials, no endpoints, no display name.

### Requirement: The accounts of a media type are read in one place
`PimdirReader::accounts_of(kind)` SHALL answer the accounts holding collections of the media type `kind`, or of any kind for `None`, sorted and deduplicated, `None` within for the ungrouped. An undeclared collection, of the empty kind, belongs to no media type, so it counts for no application's kind. The choice of an account (the configured one, the only one, or a refusal for several) and its messages stay the consumer's, under one rule for every application: a configured account is accepted on a store holding no collection yet, a first sync not having run, and refused on one whose collections name other accounts only (tests/multi_account.rs `the_accounts_of_a_kind_leave_an_undeclared_collection_out`).

### Requirement: A client reads the store by indexed, paginated getters
The store SHALL expose a read-only query surface for a client projecting the
store as a local backend, distinct from the sync seam's load-all:

- `list_collections` SHALL return every collection's `id`, `kind`, `name`,
  `parent`, `color`, `description` and `sort_order`.
- `list_items` SHALL return a page of a collection's **live** items (`deleted =
  0`), keyset-paginated by `link_id` (`link_id > after`, ordered by `link_id`,
  at most `limit`), each carrying its public `seq`, its `link_id`, flags, raw
  object hash and detail `level`; `list_summaries` and `get_item` join the kind's
  summary row and its addresses.
- `get_item` SHALL return one live item by its public id `(collection, seq)`, or
  nothing; `seq_for_link` SHALL resolve the inverse (`link_id` → `seq`).
- `count_items` SHALL return a collection's live item count.

Every item a read returns SHALL carry its `sort_key` alongside the columns above.

These reads observe only and never mutate; every write is a `PimdirWriteOp` batch
through `write`.

### Requirement: A collection pages in its kind's own order
`list_items_page_asc` and `list_items_page_desc` SHALL return a keyset page
ordered by `(sort_key, seq)` (STORAGE §9.3): ascending is A to Z for contacts and
earliest first for mail and calendars, descending is the reverse. `list_items`
keeps its `link_id` ordering and is the sweep page, for a pass that must see
every item exactly once.

The cursor SHALL be the `(sort_key, seq)` pair, since a sort key is not unique
and `seq`, unique per collection, is what makes the page total: no item skipped
or repeated across a boundary. The first page SHALL be requestable with no
cursor, so a caller never invents a sentinel above every representable key.

#### Scenario: A limit splits a tie
- GIVEN three items sharing one sort key and a page limit of two
- WHEN the collection is paged to exhaustion in either direction
- THEN each item is returned exactly once

### Requirement: An ordinary write preserves an item's ordering key
A `write` SHALL leave an existing item's `sort_key` alone unless the batch
carries a new one (STORAGE §9.3). The save is diffed rather than replace-all
and an unknown key never replaces a known one, so a key survives every sync
that does not deliberately restate it. Were it otherwise, ordering would be
reset on every pass and a consumer restating keys afterwards would race its
own sync indefinitely.

`set_sort_key(collection, link_id, sort_key)` SHALL restate one item's key, for a
store written before its kind had a convention, one whose convention changed, or
a consumer restating keys after a convention changed.

### Requirement: A collection can be renamed without losing its contents
`rename_collection(collection, new_id)` SHALL give a collection a new id and
carry its items, bindings, sources, queue rows and child collections with it, by
way of `ON UPDATE CASCADE` on every foreign key onto `collections(id)` **and** on
`bindings(collection, link_id)`, which is a parent one level down and refuses the
cascade without it. The rename SHALL also retarget the queued `move` and
`copy` rows naming the old id, pending or parked (`RENAME_QUEUE_TARGETS`,
STORAGE §15), in the same transaction, and the canonical trigger restamps the collection's items for the
change feed.

This SHALL be the only id change offered. Deleting a collection and recreating it
under a new id destroys the cache, since `ON DELETE CASCADE` takes every item and
binding with it, turning a rename into a full re-download and discarding staged
local changes.

#### Scenario: A server renames a folder
- GIVEN a synced collection holding items and a binding per item
- WHEN it is renamed
- THEN the items and their bindings follow, so the next sync is a delta rather
  than a re-download

### Requirement: A collection can be deleted
`delete_collection(collection)` SHALL remove a collection the operator no longer wants, `DELETE_COLLECTION` cascading over its items, bindings and sources with retention not applying, then `RECOMPUTE_REFCOUNTS` in the same transaction, since the cascade releases pins no statement returns (STORAGE §14). It answers whether a row went. A receipt of the collection stays, naming none (STORAGE §15.4), and the delete counts in the change cursor's `purges`, an empty collection's too, drawing no stamp (STORAGE §4.5; tests/search.rs `an_empty_collection_s_delete_is_reconciled`). A collection holding a pending or parked queue row SHALL be refused as `PimdirError::Queued { collection }` (code `collection-queued`), nothing deleted: `COLLECTION_HOLDS_ACTIONS` is asked first in the delete's transaction, since the delete would drop the action with no receipt; the operator cancels the rows first. The schema refuses the delete too, `queue.collection` being `ON DELETE RESTRICT` (pimdir STORAGE §15), so a writer skipping the check still drops nothing, refused untyped as a foreign key failure.

#### Scenario: A queued action holds its collection
- tests/store_rules.rs `a_collection_holding_a_queued_action_is_not_deleted` (pending, then parked, then dropped and deleted; a raw `DELETE FROM collections` with foreign keys on fails `FOREIGN KEY constraint failed`)

### Requirement: Items carry a message-scoped public id
Each item SHALL carry a `seq`: an integer id a consumer shows and accepts in place
of the internal `link_id`. It is a property of the **message**, not the placement:
a message filed in several mailboxes (the same `link_id`) SHALL keep the **same**
`seq` in every one, so a merged / cross-mailbox view shows it once and ids never
clash between mailboxes. The store SHALL assign a message's `seq` the first time it
inserts an item with that `link_id` in a collection of its kind, drawing from the
**store-global** `store_meta.next_seq` counter, and reuse it for every later
placement of the same `link_id` in a collection of the same kind
(`seq_for_link_any` bound with `:collection`, STORAGE §9.1), a message's only
among the rows that agree with it (below): a Message-ID spelling
an event's UID draws its own, and a collection whose kind is undeclared shares
with none of a declared kind. The counter only ever increases, so a `seq` is
**never reused** even after the message is deleted everywhere. `(collection, seq)`
SHALL be unique (one placement per message per collection). The sync seam still
keys on `link_id`; `seq` is assigned transparently on insert and is never a sync
key. This holds across accounts too: equal link ids of one kind share a `seq`
wherever they sit, which reports their equality without asserting the placements are one
thing.

### Requirement: A client can discover the store's sources
The store SHALL expose the distinct source names it has synced against (across all
collections) via `distinct_sources`, so a client can attribute its writes to a
source without configuration, a store synced as a single source returns exactly
one. This is a kind-agnostic read; it never mutates.

### Requirement: The store has a reader role of its own
A consumer that only reads SHALL be able to hold a handle that can only read.
`PimdirReader::open(dir)` SHALL open an existing store with
`SQLITE_OPEN_READ_ONLY`: it never creates the schema (that is the owner's
opening write), and refuses a schema version other than the current one with
the version error. It takes no lock (STORAGE §8), so any number of readers run
against a store an owner is syncing and none of them waits.

The handle SHALL carry the read surface alone: it SHALL NOT expose the drain,
the object sweep, a purge, a retention write, or an enqueue. `PimdirStore`
SHALL dereference to one, so a reader and an owner run the same statements and
the two roles never disagree about what the store holds.

A reader or a producer opening a directory holding no pimdir.db SHALL report
`PimdirError::Uncreated`, the same refusal as an empty database: neither role
creates the schema, and a missing file is not a SQLite failure to relay.

### Requirement: Reads are availability-aware
A read result SHALL carry each item's detail `level` (`Meta`/`Full`), so
a caller knows a body is not local (`level < Full`, `object` absent) without
probing the blob store, and can trigger a hydrate through the sync engine rather
than treating the absence as data loss.

### Requirement: Schema version
The store schema is version 1 (`user_version` 1), migrations/storage/0001_init.sql verbatim, `sql::VERSION` being the number of canonical migrations vendored at the pinned pimdir revision. Version 1 ships no migration (STORAGE §4.2, §6): an owner creates a fresh database by 0001_init.sql and `init_store_meta` (`:version`, `:derivation`) in one transaction, which also sets `user_version` 1, and opens an existing store as it stands once the open contract passes ("A store of another version is refused"). The transaction is deferred, the owner lock keeping every other writer out, so the script's leading `PRAGMA auto_vacuum = INCREMENTAL` takes (STORAGE §4.1): an immediate one holds the write lock already and leaves it unset.

`PRAGMA journal_mode = WAL` is set after the creation commits, by the owner alone ("The journal mode is chosen when the store is created").

#### Scenario: A fresh store
- tests/store_version.rs `a_fresh_store_names_this_release_and_an_identity`: `storage-v1`, the three versions at 1, a 32-digit id, incarnation 1, `blake3`, derivation 3, no sync version, `auto_vacuum` INCREMENTAL (0 under an immediate transaction, before the change)

### Requirement: A store of another version is refused
Every profile (the owner's `open` and `open_current`, the reader, the producer, and the index, which opens the store through a reader first) SHALL run STORAGE §6's open contract (`schema::check`) before it reads or writes anything, refusing, writing nothing, in this order: a database declaring tables at `user_version` 0, or whose `store_meta` names another `format` or holds no row (`PimdirError::Foreign`, `store-foreign`); one holding no schema (`Uncreated`, or `NotCurrent(Version { found: 0 })` from `open_current`); then what the release judgement refuses ("The open judgement is one pure function"): a `store_meta.format_version` other than `storage-v` followed by the store's `version`, a draft's included, or no such column, as every draft before 08 wrote (`PimdirError::Version { found }`, `store-version`, naming both versions, `found` `None` for the missing column); disagreeing stamps (`VersionMismatch`, `store-corrupt`); a store above `sql::VERSION` under an owner, and one whose `read_version`, or for a producer `produce_version`, lies above it (`Version`); a `hash_algo` other than `blake3` (`HashAlgo`, `store-hash-algo`); then, for a store at `sql::VERSION`, a schema whose text is not the canonical one ("The schema check covers the triggers"). A later store a reader or a producer opens is judged by `store_meta` alone, its schema no damage (STORAGE §4.2). Nothing is reconciled, migrated nor rebuilt, whatever the profile: a draft's store is set aside and a new one synced, which the CHANGELOG says first (STORAGE §4.2).

#### Scenario: A draft, a malformed marker, a draft-07 store, the released crates' stores
- GIVEN a store marked `storage-v01`, `storage-v`, `storage-draft-07`, `storage-draft-09`, `storage-draft-10`, `storage-draft-11`, `storage-draft-12`, `storage-draft-13`, `storage-draft-14`, `storage-draft-15`, `storage-draft-16`, `storage-draft-17`, `storage-draft-18`, `storage-draft-19` or `storage-draft-20`; a store built from pimdir 9606b43's schema verbatim (tests/fixtures/storage-draft-07.sql); a store marked `storage-v1` whose two stamps agree on version 2; and the stores io-pimdir 0.5.1, 0.7.0 and 0.8.0 wrote
- WHEN the owner's two opens, a reader and a producer open each
- THEN each is refused as `Version`, naming both versions, and pimdir.db is byte for byte as it was (tests/store_version.rs `a_store_of_another_version_is_refused_by_every_profile_and_never_written`, `a_draft_07_store_is_refused_by_every_profile_and_never_written`, `a_store_a_release_of_this_crate_wrote_is_refused_by_every_profile`, tests/stale_store.rs `a_store_stamped_past_its_marker_is_refused_for_the_marker`; with `search`, the indexer and the query client too, no index.db made, `the_index_refuses_a_store_of_another_version_and_makes_nothing`); every one fails with the marker check removed

#### Scenario: A later store
- GIVEN a store marked `storage-v2` at version 2 holding a table this crate does not know, its `read_version` and `produce_version` at 1, then `produce_version` at 2, then both at 2
- WHEN the owner's two opens, a reader and a producer open each
- THEN the owner refuses each as `Version` naming `storage-v2`; with both floors at 1 the reader and the producer open; `produce_version` 2 refuses the producer alone; `read_version` 2 refuses every profile; and pimdir.db is byte for byte as it was (tests/store_version.rs `a_later_store_opens_for_a_reader_and_a_producer_its_floors_allow`, tests/queue.rs `a_later_store_is_refused_by_an_owner_alone`), both failing where `schema::check` holds a later store to the canonical schema

#### Scenario: A foreign database, another algorithm, disagreeing stamps
- tests/store_version.rs `a_foreign_database_is_refused_by_every_profile_and_left_as_it_was`, `a_store_of_another_algorithm_is_refused_by_every_profile`, `disagreeing_stamps_are_refused_by_every_profile`; tests/queue.rs `a_store_lacking_store_meta_is_foreign`

#### Scenario: A store of storage-draft-15 keying its objects by hash
- GIVEN a store marked `storage-draft-15` whose `objects` table is keyed by the hash, as the draft stood before pimdir 8b1523d edited it in place
- WHEN the owner's two opens, a reader and a producer open it
- THEN each refuses it as `Damaged` naming `objects`, and pimdir.db is byte for byte as it was (tests/stale_store.rs `a_store_keying_objects_by_hash_is_damaged`, which names `objects_count_collect` instead against the previous schema): such a store is set aside and a new one synced

### Requirement: An object is keyed by an integer and named by its hash
The store SHALL key an object by `objects.id`, an integer drawn above every one drawn before and never reused, the hash unique on the object row alone (`objects_by_hash`), and every pointer at a body (`items.object`, `items.conflict_object`, `bindings.base_object`, `bindings.conflict_object`, `bindings.shared_object`, `queue.object`) SHALL hold that id (STORAGE §4.3, §5, §13). The crate's API SHALL keep naming a body by its hash, as the canonical statements take and answer it (STORAGE §4.4): no public type carries an object's id. The crate's own statements SHALL join pointers to objects by the id, never by the hash: the recount behind `refcount_drift` (`REFCOUNT_DRIFT`), `live_bytes` (`LIVE_BYTES`), `retained_before` (`COUNT_RETAINED_BEFORE`), the coverage's bodiless count (`COUNT_BODILESS`), and the two dangling diagnoses, which name a pointer at no object row by its id, `#` before it (`DANGLING_ITEM_OBJECTS`, `DANGLING_QUEUE_OBJECTS`), no row holding its hash.

#### Scenario: The vectors and the recount
- every vector of vectors/ passes on the integer keys, no expectation moved (the suites of spec-fidelity.md), and tests/refcount_property.rs recounts the six pointers by id against the stored refcounts, reading each pointer back as its object's hash

### Requirement: The store reads three compatibility versions
The crate SHALL read `version`, `read_version` and `produce_version` from `store_meta` (`PimdirReader::store_meta`, `PimdirStoreMeta`, `load_store_meta`'s fourteen columns), which a release judges a store by beside its marker (STORAGE §4.2, "The open judgement is one pure function"). `pimdir store info` prints the format version and the three (cli.md).

### Requirement: The open judgement is one pure function
The crate-internal `version::PimdirStoreVersion::opens(&PimdirProgram)` SHALL judge, I/O-free and from the stamps alone, whether a program opens a store (STORAGE §4.2 "Compatibility versions"), given the program's profile (`PimdirProfile`: reader, producer, owner), its own schema version, whether it is built from a draft, by its name, or a release (`PimdirFormat`) and the hash algorithms it knows, and what the store states: the six columns of `store_meta` STORAGE §4.2 names (`format`, `format_version`, `version`, `read_version`, `produce_version`, `hash_algo`) beside `PRAGMA user_version`, answering `Ok` or a `PimdirVersionRefusal` naming why. A draft program opens the store of its exact draft and no other, whatever its profile and the other columns (`Format { found }`). A released one judges by the six and by nothing else of the schema, a store above its own version included, in this order: a `format` other than `pimdir` (`Foreign { found }`); a marker that is not `storage-v` followed by the store's `version`, digits alone with no leading zero, a draft's and a missing one included (`Format`); a `version` other than `user_version` (`Mismatch`); its profile, below; an algorithm it does not know (`HashAlgo`). By its profile an owner opens a `version` from 1 to its own, the lower ones being its to migrate (`Unknown { found, own }` otherwise), a reader a `read_version` at most its own (`Read`), a producer one whose `read_version` and `produce_version` both are (`Read`, then `Produce`). `schema::check` takes the opener's profile and SHALL ask this judgement as a release (`PimdirFormat::Release`) at `sql::VERSION`, mapping `Foreign` to `PimdirError::Foreign`, `Mismatch` to `VersionMismatch`, `HashAlgo` to `HashAlgo` and every other refusal to `Version { found }`, so each refusal of "A store of another version is refused" names its cause.

A `version` above a released reader's or producer's own refuses nothing by itself (STORAGE §4.2 "A store above a program's version is judged by `store_meta` alone"): a table, a column, an index, a trigger or a view it does not know is a later version's, never damage.

`schema::check` hands the judgement the six columns and `user_version`; the schema's text stays the opener's own check after it, run on a store at `sql::VERSION` alone, a later store's schema being no damage. The draft branch (`PimdirFormat::Draft`) is run by no open since 1.0.0 and kept for the judgement's own tests.

#### Scenario: The six columns
- src/version.rs `a_release_judges_a_store_by_six_columns`: a version 1 reader and producer open a sound `storage-v2` store stamped (2,1,1), and are refused for another `format`, a marker naming another major than `version` (`storage-v1`, `storage-v3`, `storage-v02`), a `user_version` of 1 and an unknown algorithm; `a_draft_opens_its_own_draft_alone` holds a draft to the marker alone

#### Scenario: A version 1 release and a version 2 store
- GIVEN a store marked `storage-v2` stamped (version, read_version, produce_version) (2,1,1), (2,2,1) or (2,1,2), and a release at schema version 1
- WHEN each profile is judged
- THEN the owner is refused for each (`Unknown`); on (2,1,1) the reader and the producer open; on (2,2,1) both are refused (`Read`); on (2,1,2) the reader opens and the producer is refused (`Produce`) (src/version.rs `a_version_1_release_judges_a_version_2_store_by_its_floors`; `a_release_opens_the_stores_it_knows`, `a_release_refuses_a_draft_store`, `a_draft_opens_its_own_draft_alone`)

### Requirement: A store of another version is refused in one wording
`version::PimdirFormatRefusal { found, own, program }` SHALL order the store's `format_version` against the program's by STORAGE §4.2 (`order()`, a `PimdirFormatOrder`): none first, then `storage-draft-` followed by decimal digits by their number, then `storage-v` followed by digits without a leading zero by their major; any other marker on either side is `Unknown`. Its `Display` SHALL be the one refusal every program shows: for an earlier store, an earlier sync engine's, drained by it until nothing is queued, then moved aside and synced anew; for a later one, "upgrade" the program; for an unknown one, both ways named; never advising to delete the store. `PimdirError::Version` SHALL read through it for "this program", and an application names itself through it.

#### Scenario: A draft store under a release
- src/version.rs `a_store_version_is_ordered_drafts_before_releases` and `a_draft_store_under_a_release_asks_for_its_engine`: `storage-draft-13` under `storage-v1` is earlier and never "upgrade calendula", `storage-v2` under `storage-v1` asks to upgrade, `storage-v01` is unknown, and no wording says delete

### Requirement: A store has an identity and an incarnation
The crate SHALL answer `store_id` and `incarnation` with the change cursor (`PimdirChangeCursor`, `load_change_cursor`; `PimdirChangeCursor` is no longer `Copy`), and `PimdirStore::raise_incarnation(replaced)` SHALL run `raise_incarnation` and answer the new incarnation, above the copy's own and `replaced`'s by a random stride (1 to 2^31, never the next integer), for a restore to run before anything else opens the copy (STORAGE §4.5, §8). A consumer finding another id or incarnation, or a recorded stamp above the store's, treats what it derived as unknown.

#### Scenario: A restored copy
- tests/store_version.rs `a_restored_copy_raises_its_incarnation`: above the copy's own, then above both its own and a replaced store's higher one, the id kept; the test states no exact value, the statement's step being the standard's to choose
- tests/store_version.rs `two_restores_of_one_backup_answer_two_incarnations`: two copies of one store, each raised with no replaced store read, keep one id and answer two incarnations

### Requirement: The store records the sync version that wrote its sync state
The engine's first write through `PimdirSourceStore::write` SHALL record `sync::SYNC_VERSION`, `sync-v1`, with `set_sync_version` in the write's transaction, and `load` and `write` SHALL refuse a store naming another sync version as `PimdirError::SyncVersion { found }` (`sync-version`) before any verb reads or writes (STORAGE §4.3, SYNC §10). The owner's drain, unbound and file writes are no engine's and record nothing. Departure: the engine still follows sync-draft-06's rules until phase 5 of the-crate-follows-storage-draft-08; no store this crate wrote before carries a sync version, being refused for its marker.

#### Scenario: Another engine's sync state
- tests/store_version.rs `the_engine_records_its_sync_version_and_refuses_another`: a load records nothing, the first write records `sync-v1`; a store naming `sync-draft-06` refuses the load and the write, pimdir.db unchanged

### Requirement: A cached statement keeps its plan
Every connection `prepare_connection` sets up SHALL turn on the query planner stability guarantee (`SQLITE_DBCONFIG_ENABLE_QPSG`, SQLite 3.20 or later), so a statement the connection caches runs as compiled whatever it is bound to. Without it SQLite compiles a statement again on its next step whenever a parameter it binds sits in a term the planner compared with a partial index's literal condition (`collection = :collection` beside `items_deleted`'s `deleted = 1` once constant propagation fixes the column), in case the value lets the index serve: no canonical statement binds a value such a condition could match, no store carries `sqlite_stat4`, and the `LIKE :pattern` reads open with a wildcard, so the guarantee changes no plan and only stops the recompiling. On the 517k Enron bench it was every load statement of every collection: 55% of a no-op sync's instructions (2.5 s of CPU to 1.05 s), and the query table's pages and threaded pages 5 to 60% faster, no count slower.

#### Scenario: A statement bound to three collections
- src/client.rs `a_cached_statement_is_not_compiled_again_per_binding`: `load_summaries_by_link` run for three collections on a prepared connection over the schema reports no re-preparation (`SQLITE_STMTSTATUS_REPREPARE` 0, which it was not before the change)

### Requirement: Every writing connection deletes securely and syncs fully
Every connection the crate opens on pimdir.db or index.db (`prepare_connection`: the owner's, the reader's, the producer's, the index's, the store attached there included) SHALL set `foreign_keys = ON`, `synchronous = FULL` and `secure_delete = ON`, with `fullfsync = ON` where `target_vendor` is `apple`, whose `fsync` leaves the drive's cache unflushed, and a busy timeout, `BUSY_TIMEOUT`, 30 s, so a reader or a producer waits out the owner's write transaction (STORAGE §4.1, §11.5). A read-only connection sets them too: a pragma it cannot use costs nothing.

Every such connection SHALL also set `PRAGMA journal_size_limit` to `JOURNAL_SIZE_LIMIT`, 4 MiB (STORAGE §4.1): just above the 1,000 pages of 4 KiB the default automatic checkpoint lets a WAL reach, so a WAL in its steady state is reused and never truncated, while one a large batch grew goes back to 4 MiB once checkpointed. SQLite's own default for Android, 1 MiB, would truncate and grow the file again on every checkpoint cycle of a desktop connection.

#### Scenario: The pragmas
- src/client.rs `a_connection_syncs_fully_deletes_securely_and_waits`, `a_connection_bounds_its_checkpointed_wal`

### Requirement: Freed pages go back to the filesystem
`PimdirStore::purge_retained_before`, `purge_items`, `evict_before`, `release_before` and `collect_garbage` SHALL each run `PRAGMA incremental_vacuum(VACUUM_PAGES)` once their transaction committed, when it removed rows (a purged item, an evicted or released public id, an object row dropped), giving at most `VACUUM_PAGES`, 4,096 pages (16 MiB of 4 KiB pages), back to the filesystem (STORAGE §4.1): each moved page is written to the WAL once, so the pause stays bounded and a larger free list goes over the next calls. The store keeps `auto_vacuum = INCREMENTAL`, which frees nothing until asked; one created without it gives nothing. The rows being committed already, a vacuum that fails is logged (`warn`) and never the caller's error. pimdir.db shrinks at the checkpoint that follows.

#### Scenario: A large purge
- GIVEN 1,500 bodiless messages with long subjects, dropped and so retained
- WHEN they are purged and the collector runs, then the WAL is checkpointed
- THEN pimdir.db is under half its filled size (tests/gc.rs `a_large_purge_gives_its_pages_back_to_the_filesystem`; the file kept its size before)

### Requirement: An erase removes an item's bytes
`PimdirStore::erase(collection, seq)` SHALL run STORAGE §11.5 on the store, in order: the item's purge when it is retained, else `delete_unbound_item` when it is live and no source binds it, the pins released in the same transaction; the collector (`collect_garbage`); which flushes every directory it unlinked in before it answers ("A blob rename is durable"), so the erase never reports unlinks a power loss could undo; then `PRAGMA main.wal_checkpoint(TRUNCATE)` on pimdir.db, again until it reports every frame checkpointed, at most `CHECKPOINT_TRIES` (3) waits on the busy timeout before `PimdirError::Busy`. A live item a source binds SHALL NOT be purged (`PimdirEraseReport::erased` false), its source removing it first. The collector and the checkpoint run whether or not an item was purged, so an erase a reader stopped finishes when run again. Where an index is kept, `PimdirIndex::erase` (feature `search`) SHALL then refresh the whole feed in the floating zone the index records, which deletes the item's placement, its bodies and the thread rows it gave (search.md), run `optimize_text` under index.lock, and checkpoint index.db the same way. With `secure_delete` on every connection, the item's key, subject and addresses are then in no byte of pimdir.db nor its WAL, and its body's words in none of index.db nor its WAL; a body another item names, a backup, quarantine/ and the filesystem's own copies stay. pimdir.db is checkpointed before the index's refresh rather than after it: the index reads the store through a read-only attachment, which writes no frame.

#### Scenario: Both files lose the erased mail
- GIVEN a store holding two mails and an index over both, one mail then retained
- WHEN the owner erases it and the index erases after it, both handles still open
- THEN its key, subject, address and body words are in no byte of pimdir.db, index.db and their WAL, both WAL truncated, its body unlinked, and the kept mail still found; without `optimize_text` its words stay in a full-text segment, without `secure_delete` its rows stay in the pages their delete freed, without either checkpoint they stay in a WAL (tests/erase.rs `an_erased_mail_leaves_both_files`, each failing on a scratch copy with its step removed)

#### Scenario: A bound live item
- GIVEN a live mail its source binds
- WHEN the owner erases it
- THEN nothing is purged and the item stays (tests/erase.rs `a_bound_live_item_is_not_erased`; tests/cli_erase.rs `the_erase_verb_erases_a_retained_mail_from_both_files` for the CLI's refusal and its erasure)

### Requirement: Store files are the user's alone
On Unix the crate SHALL create every directory of a store (its own and every parent it makes, objects/, the shard directories, quarantine/) `0700` through `client::modes::create_dir_all` and `create_dir`, and every file `0600`: a blob and a writer's temporary through `modes::options`, a lock file by its own open, index.hits through `modes::options`, pimdir.db and index.db created empty `0600` before SQLite opens them (`create_database`), which gives their `-wal`, `-shm` and journal that mode, SQLite copying the database's own. The directory a store is created in (no pimdir.db there) SHALL be restricted `0700`, whoever made it. Every profile (the owner's two opens, the reader, the producer, and the index through its reader) SHALL refuse, before opening anything, a store whose directory or pimdir.db has a permission bit of its group or of others set, or another owner than the process's effective user, as `PimdirError::Exposed(path)` (`store-exposed`) naming it: refused rather than opened on the user's word, the user restricting it (`chmod 700`, `chmod 600`). Every lock file (owner.lock, objects.lock, index.lock) SHALL be opened without following a link, `O_NOFOLLOW` through rustix on Unix, `FILE_FLAG_OPEN_REPARSE_POINT` on Windows with the file read back as no link, a check by `lstat` before the open elsewhere; a link there fails the open as `PimdirError::Exposed` naming it. Every connection SHALL set `PRAGMA trusted_schema = OFF` and, on SQLite 3.26 or later, `SQLITE_DBCONFIG_DEFENSIVE`: every store is opened as one from elsewhere, whoever created it, since the canonical schemas and statements run under both (STORAGE §18).

Departures: on Windows no access list granting the user alone is set, a store's directories and files taking the one their parent hands down, and nothing is refused there as exposed; std names no access-list call, and the Windows lock open compiles by reasoning alone, no Windows target building here.

#### Scenario: A created store's modes
- GIVEN the umask cleared
- WHEN a store is created two directories down, a body staged, applied, another quarantined, and an index built
- THEN every directory is `0700` and every file `0600`, pimdir.db's and index.db's `-wal` and `-shm` and the three lock files included (tests/store_files.rs `a_created_store_holds_directories_0700_and_files_0600`, `the_index_files_are_0600`), and a directory made `0755` before the store was created in it is `0700` after (`a_store_created_in_an_open_directory_restricts_it`)

#### Scenario: A store others can read
- GIVEN a store whose directory is `0755` or `0770`, or whose pimdir.db is `0644` or `0602`
- WHEN each profile opens it
- THEN each is refused as `Exposed` naming that path, and restricted again it opens (tests/store_files.rs `a_store_others_can_read_or_write_is_refused_by_every_profile`)

#### Scenario: A link where a lock belongs
- GIVEN owner.lock, objects.lock or index.lock a symbolic link to a file elsewhere
- WHEN the owner opens, a producer stages, the collector runs or the index refreshes
- THEN the open fails as `Exposed` naming the lock file and the link's target is not created (tests/store_files.rs `a_link_where_a_lock_belongs_is_never_followed`, `a_link_where_the_index_lock_belongs_is_never_followed`)

#### Scenario: An untrusted connection
- src/client.rs `a_connection_trusts_no_schema_and_defends_its_file`: `trusted_schema` reads 0, the defensive flag is on, and a write to `sqlite_schema` under `writable_schema` is refused

### Requirement: A recorded error carries no credential
`PimdirStore::fail_action`, which the drain parks through, SHALL record its error text through `security::scrub`: a URL's userinfo, the value of an `Authorization`, `Proxy-Authorization`, `Cookie` or `Set-Cookie` header to the end of its line, a `Bearer` token, and the value after `=` or `:` of a key ending in `password`, `passwd`, `pwd`, `token`, `secret` or an API key's spelling, each written `***`, the rest kept (STORAGE §9.2, §18). It is the one column the crate records error text in (`queue.error`); `checkpoint`, the round cursors, `capabilities.detail` and `retained_by` are a connector's or the crate's own values, which a connector keeps free of credentials (SYNC §12). Errors the crate returns are not recorded and keep their text.

#### Scenario: A parked error
- tests/queue.rs `a_parked_error_is_recorded_without_its_credentials`; src/security.rs `a_credential_is_scrubbed_and_the_rest_kept`

### Requirement: A path built from a name stays in its directory
`security::path_component(name)` SHALL answer a name as one path component: every `/` and `\`, NUL, control character (U+0001 to U+001F, U+007F to U+009F) and bidirectional formatting character STORAGE §18 lists replaced by `_`, an empty name, `.` and `..` written as underscores, so a directory joined with it names a path in that directory. The crate itself builds no path from a name: `pimdir export` numbers its files and names a body by its checked hash, and no verb saves an attachment; the function is for a consumer that does (a file source mirroring a folder, an attachment saved).

#### Scenario: Hostile names
- src/security.rs `a_name_stays_one_component`

### Requirement: The two schema stamps must agree
`PRAGMA user_version` and `store_meta.version` mirror one another (STORAGE §4.2), so a store where they differ is corrupt rather than a store at either version. Every profile SHALL compare `store_meta.version` with the store's own `user_version`, not with this crate's version, and refuse a disagreement with `PimdirError::VersionMismatch` (`store-corrupt`). A store holding no `store_meta` row does not say it is a pimdir store (STORAGE §3), and is refused as `Foreign`.

### Requirement: An unknown flag set is stored as NULL
The `flags` column keeps two absences apart (STORAGE §13): `NULL` means nothing has
read the item's markers, `'[]'` means it is known to carry none. The store SHALL
write `NULL` for an unknown set and decode `NULL` back to one, so a placement
whose markers were never read never claims to carry none.

A queue payload carries a known set (STORAGE §15.3): an action stating an unknown one encodes it as `null`, which no schema at `v: 1` takes, so the producer refuses it at the enqueue as `PimdirError::Action` naming `flags`, never queueing it as a deliberate clearing of every flag.

### Requirement: Producers append, only the owner pops
The store SHALL support the pimdir action queue: any process may act as a
producer whose sole write is the single enqueue transaction (ensure_collection,
the object upsert of a pre-written blob, `PIN_OBJECT`, the queue insert, in that
order, so the refcount invariant holds at every statement, STORAGE §15.1).
`enqueue` SHALL take the body the action names as a `PimdirObject`, hash and
size together, so a first-seen body cannot be pinned without its row; a body
the store already indexes MAY be left out. An enqueue naming a body this
producer did not stage inside the window it still holds (neither staged whole
and unpinned, nor possibly streamed) SHALL take the staging lock shared before
its transaction and verify the file against its name under it, as a write
skipping a held body does (STORAGE §5, §8): a body the blob directory does not
hold is `PimdirError::Io` (`NotFound`), one failing its name the failure a
write meeting it answers (`InvalidData`, naming it), and nothing is queued, no
object row created nor recreated. An enqueue that fails SHALL close a window it
alone opened, so a refused producer keeps no collector out. Only the owner SHALL read-and-remove
queue rows: each pending action is applied to items and bindings and its row
deleted in the same transaction, so application is exactly-once and never
partially visible.

The drain is store-wide: `drain` reads `LIST_PENDING_ACTIONS` across every
collection in append order (STORAGE §15.2), a per-collection drain breaking the
order a `move` into one collection followed by an edit there relies on, and
`PimdirPendingAction` names its `collection`. A drain has three outcomes per
row. A failure of the store (a refused rebind, a constraint, a malformed
payload, a `move` or `copy` into a collection of no declared kind) is permanent
for the row and SHALL park it, `error` set, the attempt counted, the rows behind
it proceeding. A failure of the environment (`PimdirError::Busy`, an I/O
failure, SQLite busy or locked) SHALL bump `attempts`, leave the row pending and
proceed to the next row, the report counting it `retried`; a row reaching
`PimdirProducer::MAX_ATTEMPTS` is parked instead. The handle draining is not the
source an action is for: an action against an existing item SHALL run as a
source binding it, this handle's own where it does and else the first that
does, and an `add` as a source syncing the collection (`COLLECTION_SOURCES`),
this handle's own where nothing does yet, so a store-wide drain never binds a
source to a collection it does not sync. A `remove` of an item that is absent
is success. A claim that deletes nothing
(`CLAIM_ACTION`) is a row another handle applied or a cancellation removed, and
SHALL count as skipped, never as applied. Parked rows are queryable and never
silently deleted.

An action the owner cannot apply at all (a kind it does not recognise, or one it
recognises but lacks the capability to perform) is **skipped and left pending**,
never parked, so another owner can perform it.

#### Scenario: A drain by a source that holds no binding
- GIVEN a queued flag change and a queued `add` on a collection one source binds
- WHEN another source's handle drains the queue first
- THEN both apply as the binding source, which binds the create, and the
  draining source binds nothing there

### Requirement: Queued bodies are pinned
An object referenced by a pending queue row's `object` SHALL count as
referenced under the incremental refcount scheme, so garbage collection never
sweeps a body between enqueue and apply. The pin is taken at enqueue and released
when the row is deleted, with the applied item's own reference taken in the same
transaction.

### Requirement: Collection generation is the handle-space epoch
`collections.generation` SHALL start at 1 and be bumped only by the owner, in the
same transaction as a handle-space rebuild (rekey). It SHALL be exposed on the
read surface so frontends derive epoch-dependent protocol values (an IMAP
UIDVALIDITY) from the store alone. Ordinary syncs, full resyncs from an expired
checkpoint, and content changes never bump it.

### Requirement: Pending actions are readable
The read surface SHALL expose a collection's pending (non-parked) actions in
append order, so a frontend can overlay them on its item projection for
read-your-writes, and the store's as a whole (`list_pending_actions`), each
naming its collection.

A pending row whose payload does not decode SHALL be listed beside the rows that decode, never fail the listing (STORAGE §15.4; finding G1, cardamum CD1, himalaya HM2, calendula CL1): as `PimdirAction::Unknown` with its kind and payload verbatim, the signature of `pending_actions` kept, until the drain parks it. `codec::payload_outcome` tells it malformed and `codec::action_from_payload` names its error; `pimdir queue list` prints that error on the row (tests/generated/reader.rs, its known-included twin failing before and run since). `pending_arrivals` SHALL list such a move or copy into the collection the same way, where it failed the listing (tests/queue.rs `a_malformed_arrival_is_listed_opaque`, failing on 769dfba).

### Requirement: The drain reads a target as a load of its links answers it
A drained `copy` or `move` SHALL read its target through the projection a `Links` load answers (`write::retain_links`, shared by the load and the drain): a create the store offers this source for an item it lacks is no live placement there, so the create joins that item as `store.mutate` does (pimdir SYNC §7, §10; STORAGE §14), where the drain minted a second item under a `dup:` key (K4; tests/drain_copy.rs, failing before). For an action whose item one source binds, the drain SHALL leave the rows `store.mutate` leaves for the mutation it maps to (tests/vectors_sync.rs `every_expressible_mutate_vector_drains_to_its_rows`, 17 mutate vectors, none disagreeing).

### Requirement: The Annex A revision is public
The revision summaries are derived under (`store_meta.derivation`, STORAGE §6) SHALL be the public constant `summary::DERIVATION`, outside `client`, the one the store stamps (android AN3, pimdir audit-2026-11-12 A5).

### Requirement: A reader may overlay a collection's pending actions
A reader built with `with_pending` SHALL project a collection's pending actions
over its committed items, in row `id` order, so a consumer sees its own staged
writes before the owner applies them. The fold SHALL cover the kinds that
address an existing item: `set-flags`, `remove`, `move`, `copy` and `update`.
Each keeps the item's public id, a `seq` following the link id store-wide, so
the overlay SHALL NOT invent an identifier.

A pending `set-property` changes no item row a listing shows: `item_properties` folds it ("A reader overlays a pending set-property on its collection").

A pending `add` SHALL NOT be projected as an item: it has no `seq` until the
owner applies it, and it is a request to create an item rather than one. The
reader SHALL report pending creates apart, as rows and as a count.

An `update` stating `if_match` SHALL fold only when it names the body the item holds at that point of the fold, the edits folded before it included: one naming another will park at the drain (STORAGE §15.3), so the overlay shows the item as the drain will leave it (tests/overlay.rs `an_edit_that_will_park_is_not_folded`). An `update` meeting a conflict its `resolves` does not name, or stating it over none, parks too (STORAGE §15.3), and the binding the drain runs it through is the owner's choice, which a reader does not know: an ordinary `update` SHALL fold only while the item and every binding of it are in no conflict, and a resolution only when it names the item's diverging body where the item is conflicted and either names a conflicted binding's or finds none conflicted with the item conflicted, each conflict it settles read as settled by the rows after it (tests/item_conflict_settle.rs `a_queued_update_settles_only_the_conflict_it_resolves`, `a_queued_resolution_runs_through_the_binding_it_names`). The overlay may so hide an ordinary `update` the drain applies through a binding in no conflict, never show one it parks.

A parked row SHALL NOT overlay, its error asserting that it will not be applied
without an operator. A pending row whose payload the reader cannot decode
SHALL be skipped by the overlay, never fail the read: the drain is what parks
it, and `pending_actions` lists it opaque, as above. A row
whose action, or whose payload version, the reader does not know SHALL be
listed by every pending read, the strict one included, as `PimdirAction::Unknown`
with its action and its payload verbatim, and folded into nothing (STORAGE
§15.4): it is somebody's write the reader cannot show, never one it may hide,
and failing on it would fail every read until a later owner applies it
(tests/store_rules.rs
`a_reader_lists_a_row_of_a_later_payload_version_and_folds_nothing`;
tests/queue.rs `an_unknown_payload_stays_pending_untouched_and_listed`). Before
draft-10's second batch such a row was left out of every read.

A row the drain would park SHALL fold into nothing (STORAGE §15.4): an action on an item no source binds where the owner settles it alone (§15.3: a `set-flags` or an `update` where a source syncs its collection, a `move` or a `copy` anywhere, its arrival brought nowhere), a `move` into a collection of no declared kind, and a row the owner's capability backstop parks (§15.6, the producer's gate run again over the row). A folded `update` SHALL carry the summary and the sort key the owner derives from its new body (Annex A), read from the blob directory, the item paged by that key: a restated item is read apart from the committed page and kept where its folded key falls past the cursor, so a keyset walk lists it once (tests/overlay.rs `an_item_no_source_binds_folds_as_the_owner_settles_it`, `a_move_into_an_undeclared_collection_folds_into_nothing`; tests/generated/overlay.rs, findings G2 and G3 lifted, and the page and address faults it caught on the way: a restated item listed twice, its addresses joined twice).

The overlay SHALL be chosen when the reader is built rather than per call, so
one handle cannot answer two ways about one collection.

An item a pending `move` or `copy` brings into a collection SHALL arrive as the owner would leave it there: its committed row in the collection it leaves, with the rows queued on it there before the `move` or `copy` folded in order as that collection's own read folds them, then the rows queued on it in the target (STORAGE §15.4, rows applied in order; the owner's move carries the source's flags as the earlier rows left them). A row queued in the source after a `copy` stays the source's, and the first `move` or `copy` into the collection is the one it arrives by. The queue is walked once for every arrival (tests/overlay.rs `an_arrival_carries_the_flags_queued_on_it_before_its_move_or_copy`; the arrival showed its committed flags before, the source's rows read only for an item in a conflict).

An overlaid page SHALL keep the meaning an unoverlaid one has: it comes back
short only where the collection ends. A staged removal drops a row the statement
returned, so the fold SHALL read past the limit by the number of pending
removals and cut back to the limit afterwards, rather than returning a page
shortened in the middle of a collection. A caller therefore pages until a short
page, as it always did, and a whole-collection scan written that way does not end
early.

### Requirement: A reader says whether the queue changes a collection's read
`PimdirReader::overlay_quiet(collection)` SHALL answer whether no pending action changes what a read of `collection` shows with the queue folded in, by the overlay's own fold: no `set-flags`, `update` or `remove` on one of its items, no `move` out of it, no `move` or `copy` into it, no `add` superseding one of its items. A `copy` out of it, a pending create and a row the overlay skips leave it quiet. It answers so whether or not the reader itself overlays, so a consumer reading committed rows for speed knows when they are what the overlay would show (tests/overlay.rs `a_collection_is_quiet_until_an_action_changes_what_its_read_shows`).

> Initial seed spec (Cairn adopted 2026-07-31): captures the store's core
> guarantees; further capabilities may be spelled out as they are touched.

### Requirement: A binding's unresolved conflict is persisted
The `bindings` table SHALL carry `conflicted` (INTEGER, `0`/`1`) and
`conflict_revision` (TEXT, nullable), and the store SHALL round-trip both
through `PimdirBinding`. `conflict_revision` SHALL be written and read as
meaningful only while `conflicted` is set, so a resolved binding cannot hand a
stale revision to the next sync.

The table SHALL additionally carry `conflict_object` (INTEGER, nullable, an
object's `id` referencing `objects(id)`, read and written as the body's hash), round-tripped through `PimdirBinding` and,
like `conflict_revision`, meaningful only while `conflicted` is set. It holds
the diverging remote body at the revision beside it, so that resolution can read
base, local and remote from the store alone.

This is distinct from the item-level `conflicted` / `conflict_object`, which
records a cross-source divergence; a store SHALL persist the two independently.
Without the binding pair the sync layer loses its memory of an unresolved
conflict across a restart, re-derives the push its remote already rejected on
every run, and never converges.

#### Scenario: The three bodies are readable without a remote
- GIVEN a conflicted binding written by a sync
- WHEN it is read back after a restart
- THEN its base, its local body and its diverging body are all readable from the store

### Requirement: An item is retained, never deleted, when its last binding goes
`items` SHALL carry `retained_at` (TEXT, RFC 3339, nullable) and `retained_by`
(TEXT, nullable). When a write batch leaves an item held by no source, the store
SHALL **retire** the row rather than delete it, unless another collection of the
same account holds the identity live: that is a move, or one of two filings, and
the row is retired then purged in the same transaction (`HELD_ELSEWHERE` bound
to the retiring body, so a holder of another body or none keeps the row,
`PURGE_ITEM`, `release_pins`), the holder pinning the body and the purge counting
in `store_meta.purges` (STORAGE §11). Otherwise the retirement is: `deleted` set, `retained_at`
stamped by SQLite (`strftime('%Y-%m-%dT%H:%M:%fZ','now')`, so the crate needs no
clock), `retained_by` set to the source whose removal retired it, and
its body (`object`) kept. The item's now source-less bindings SHALL be deleted with it,
so a retained row carries `deleted = 1` and no binding at all: the persisted form
of a removal that has finished propagating.

`retained_at` records when the **last binding vanished**, not when a server
deleted the item (unknowable). A revive clears it, so restore-then-redelete
restarts the clock.

The trash (`list_retained`, `count_retained`) SHALL list every `deleted = 1`
row, a tombstone a source that may not push still holds included, so a delete
nothing can deliver is visible rather than lost (STORAGE §11); `PimdirRetention::at`
is `None` until the last binding goes.

A retained row SHALL keep its bodies pinned: the hub keeps an unbound item, so the
diff releases only the bindings' references and the row's own stay counted, and
garbage collection never sweeps a retained body. Revive and purge release the row's
pins.

### Requirement: Retained rows are hidden from the sync seam
`LOAD_ITEMS` SHALL exclude retained rows (`retained_at IS NULL`), so a retained
item is absent from `load_hub`, from `load` and from every projection. This is
SYNC §3's "a retained item is projected for nobody": the merge reconciles only what
`load` returns, so a retained item is never re-derived, re-added or re-pushed,
on a delta sync or a full resync. It is likewise absent from the live client
read surface, which already filters `deleted`.

### Requirement: Purge is the only true delete
The store SHALL expose the retained set and the only operation that destroys
data:

- `list_retained(collection, after, limit)` SHALL return a keyset page of a
  collection's retained items (`seq > after`, ordered by `seq`, at most `limit`),
  each carrying its `seq`, `link_id`, flags, level, object hash, object size,
  `retained_at` and `retained_by`, and its summary and addresses.
- `count_retained(collection)` SHALL count a collection's retained items, and
  `retained_bytes()` SHALL total the distinct object sizes the store's retained
  items hold, an upper bound on what a purge reclaims (a body a live item also
  points at survives).
- `purge(collection, seq)` SHALL delete one **retained** row, reporting whether
  it existed; a live item is never purged through it.
- `purge_retained_before(cutoff)` SHALL delete every retained row across the
  store whose `retained_at` is **strictly before** the caller's RFC 3339 cutoff
  (an item retained exactly at the cutoff is kept), reporting the rows removed
  and never bytes, which the collector frees.
- `purge_items(items)` SHALL purge the retained rows a list of collection and
  public id names in one transaction, each as `purge` does, skipping a live or
  missing one and reporting how many went: one account's sweep commits once.

Every purge SHALL release the retained row's object pin and let the existing
refcount and garbage collection path unlink the blob once nothing references it;
there is no second collector. Retention itself is unconditional: *whether* a
delete is terminal must be identical for every opener, so only *when* to reclaim
is the caller's policy.

### Requirement: A reappearing link id revives its retained row
An item inserted while a retained row holds the primary key `(collection, link_id)` SHALL revive that row: `deleted`, `retained_at` and `retained_by` cleared, the new content adopted, the message's `seq` kept (ids are never reused). One branch serves both a source-side resurrection and a client-staged `add`, so restoring a retained item needs no new action kind: `Add` over the values the row still holds is a restore. A duplicate-link-id check on the apply path SHALL exempt retained rows. A message revives only a retained row it agrees with, on its size too where both state one ("Another message under a held Message-ID is minted apart" in [sync](sync.md)). A revive of a message over an incoming placement carrying no body SHALL keep the retained body at `Full`, its bases adopting it (STORAGE §11.1): a `Meta` listing reviving a row must not discard what the store still holds.

### Requirement: A mutable revive waits at Meta
A bodiless placement of a mutable kind (a card, a calendar resource, a file) reviving a retained row SHALL revive it holding no body, at `Meta`, for the upgrade to fetch, and SHALL keep the retained body as a retained item of its own, keyed over the reviving binding's handle and minted again over a held key, its summary and sort key the retained row's, its body's own, never the reviving member's, reported `Overruled` (pimdir STORAGE §11, §11.1, SYNC §6): the member's revision names the body its server holds now, which may not be the one the row held, and kept as the item's that body would read as a local edit and be pushed over it.

#### Scenario: A file restored on its server
- GIVEN `Notes.txt` retained with its body `n1` after its server deleted it
- WHEN the next round lists it under its id at a new revision `e2`, carrying no body
- THEN the row revives under its key and `seq` at `Meta`, its base at `e2` naming no body, `n1` is a retained item under `dup:<id>#<id>` reported `Overruled` after the member's `Added`, and nothing is pushed (vectors/sync/108)

#### Scenario: A card restored unread under another name
- GIVEN a card retained with its body `c1` (Jane Doe)
- WHEN the next round lists it at `r2` as Jane A. Doe, carrying no body
- THEN the revived row takes the member's sort key and `c1` is kept under `jane doe`, the one its own bytes give (vectors/sync/232, failing on 55d2702, which kept the member's: finding G12 of tests/generated)

#### Scenario: A card restored carrying another body
- GIVEN a card retained with its body `c1` (Jane Doe)
- WHEN the next round lists it at `r2` as Jane A. Doe, carrying its body `c2`
- THEN the row revives holding `c2` at `Full`, based and agreed on it, reported `Added` alone, and `c1` is released, kept apart for no kind (pimdir STORAGE §11.1; vectors/sync/233, failing on an engine keeping the retained body as the bodiless revive does)

### Requirement: An owner skips the actions it cannot apply
An action kind the store does not recognise SHALL decode as an opaque action (kind and raw payload) rather than an error, so one queue can carry store mutations any owner applies beside capability-bound intents (a mail submission) only a specific owner can perform. An Annex B.2 intent SHALL decode the same way once its type has read it strictly, a malformed one parked (below). The opaque action's body is the row's `queue.object`, which the queue reads answer as its hash (`object_hash`) and fill in: `codec::action_from_payload`, reading the payload alone, names none, and an intent's payload never names its body. A payload unknown to this crate, its kind one it holds no schema for or an integer `v` other than 1 for a kind it knows, SHALL be kept the same way and read no further, whatever its other members hold (STORAGE §15.2, §15.3): the drain leaves its row pending and untouched, never parks it as malformed, and runs no gate nor backstop on it, an intent at a later version included. A payload of a known kind that is not a JSON object SHALL still park, there being no `v` to read, as SHALL one stating no `v` or one that is no integer, which names no version a later owner would know (tests/queue.rs `a_known_action_stating_no_usable_version_parks`; src/codec.rs `a_known_action_stating_no_usable_version_is_malformed`).

The drain SHALL **skip** a row it cannot apply: the row stays pending, `error` `NULL` and `attempts` unbumped, is never parked (parking means permanently unappliable), and never blocks later actions in the same collection. The drain report SHALL count skips beside applies and parks.

#### Scenario: A later producer's payload
- tests/store_rules.rs `an_unknown_payload_version_is_skipped_not_parked`

### Requirement: A queued action can be cancelled or acknowledged
`drop_action(action)` SHALL delete one queue row, pending or parked, releasing its
object pin in the same transaction, and report whether the row existed. It
withdraws a row by request and records no receipt. The row is named by the
handle its enqueue answered or by a bare id (below, "An enqueue answers a
handle").
`acknowledge_action(id, seq)` SHALL acknowledge an intent an owner performed
out of band: delete the row, pending or parked, release its pin and record its
receipt (`record_receipt`: the row's id, the collection it was queued on,
`seq` the item it left when the performer knows it), in one transaction,
recording nothing when the row is gone (STORAGE §15.5). `fail_action(id, error)` SHALL record a failed attempt:
`None` bumps `attempts` and leaves the row pending (transient), `Some(error)`
parks it (permanent). A collection's pending actions SHALL expose each row's
`id`, since callers act on rows by id.

Cancelling is an owner write, and it is the only retraction a queued create
has: the kinds that address an existing item are retracted by their inverse
instead, a `set-flags` stating no `base` being absolute rather than a delta.
`PimdirStore::cancel_action(dir, id)` SHALL therefore perform it as a scoped
operation, opening the store as owner, cancelling one row and releasing the lock
before returning, so a consumer that is otherwise a reader and a producer never
holds a handle that could drain the queue or sweep the objects. It SHALL NOT
create a store it cannot find (`PimdirError::Uncreated`), and a store another
process owns SHALL fail fast rather than wait.

It SHALL open the store through `open_current`, never `open`: a consumer cancelling a row owns the store for one write and SHALL NOT create it. A store the open contract refuses is refused here too, left as it was.

#### Scenario: A cancel on a store of another draft
- GIVEN a store marked `storage-draft-20` whose `summary` carries a column that draft added, and a queued row
- WHEN a consumer cancels the row through `cancel_action`
- THEN it answers `Version`, and pimdir.db, the row included, is left byte for byte as it was (tests/open_current.rs `a_cancel_leaves_a_store_of_another_draft_as_it_was`)

### Requirement: The store owns the content hash
The crate SHALL implement BLAKE3 at its default 32 bytes, the one algorithm the format names (STORAGE §5), and encode a digest as STORAGE §5 requires, in lowercase base32 (RFC 4648, no padding), 52 characters, since the hash is also a path component and a single-case, filesystem-safe alphabet is what keeps the blob path valid everywhere.

`hash::hash` and `hash::PimdirHasher` SHALL give the digest, whole and incremental, and a store, a reader and a producer SHALL answer it too (`hash`, `hasher`), so a consumer hashes through the store it writes to. An object's name is its hash: two processes disagreeing about it write bodies neither finds and dedup against nothing, and nothing errors while they do it.

### Requirement: A store declares its algorithm once and is refused on a mismatch
A store SHALL name `blake3` in `store_meta.hash_algo`, written by `init_store_meta` itself, whose `:hash_algo` is gone (STORAGE §4.3, §5); the crate SHALL offer no other algorithm (`hash::HASH_ALGO`; `PimdirHashAlgo`, `Sha256_128` and `PimdirStore::open_with_hash` are gone, and `sha2` with them). Every profile SHALL refuse a store naming another algorithm as `PimdirError::HashAlgo { found }`, naming it, never read as corrupt (STORAGE §6 step 2).

#### Scenario: A store naming SHA-256
- tests/store_version.rs `a_store_of_another_algorithm_is_refused_by_every_profile`

### Requirement: A write reads only the rows its batch names
`write` SHALL load the hub narrowed to the link ids its batch touches (`LOAD_ITEMS_BY_LINK`, `LOAD_BINDINGS_BY_LINK`, and the `_by_link` loads of the summaries, the addresses and the lists, a seek per id), resolving each dropped handle and each upserted handle to its link id first (`LINK_FOR_HANDLE`, served by `bindings_by_handle`), so a handle bound to another link id is in the batch's diff.

The diff only ever names rows the batch named, so the rest of the collection would be read, cloned and merged to conclude that nothing changed, and that read, not the writes, is what a small write actually costs: it grows with the mailbox instead of with the batch. Both sides of the diff are narrowed the same way, so every comparison the persistence step makes and every object reference the refcount step counts sees exactly what it would have seen in full.

#### Scenario: One flag on one message in a large mailbox
- GIVEN a collection holding many items
- WHEN a batch upserts one placement
- THEN the rows read do not grow with the collection

### Requirement: Every column the update writes is in the diff
The row diff that decides whether an item needs an `UPDATE` SHALL compare every column `UPDATE_ITEM` writes. A column left out is a column that can never change again: the diff reports the row unchanged and no statement is issued for it.

#### Scenario: A restated sort key
- GIVEN a stored item whose key was derived once
- WHEN a write carries a different key and nothing else changed
- THEN the stored key becomes the new one

### Requirement: A descending page reserves no key
The first page of every paged read, ascending ones included since storage-draft-10 coalesces their cursor (STORAGE §9.3), SHALL bind a `NULL` cursor rather than a key no real one is expected to outrank or the empty key and `seq` 0. A sort key is arbitrary text a writer derives, so no value is reserved: a sentinel hides everything sorting above it from every descending page, permanently, while the count still reports it.

#### Scenario: A key above the sentinel
- GIVEN an item whose key outranks any fixed sentinel
- WHEN the collection is paged in both directions
- THEN both directions page every item

### Requirement: The drain claims a row before applying it
`drain` SHALL delete the queue row it is about to apply as the **first** statement of the savepoint applying it (`CLAIM_ACTION`), and skip the action when that delete returns nothing.

The pending rows are read outside any transaction, so a second owner may hold the same list; deleting at the end has both apply the row, and `add` and `copy` are not idempotent. Claiming first makes exactly-once a property of the statement rather than a convention about who runs the drain.

### Requirement: A blob rename is durable
Writing a blob SHALL go through a temporary file named uniquely to the writer (the body's name, the process id, a per-process counter and the time, created exclusively), in the shard directory for a whole body and in objects/ for a streamed one, so two processes storing one body never write, then link, each other's bytes; a temporary another writer holds is left alone, and a failed write removes its own. The no-replace move SHALL be flushed before the write reports success: the shard directory synced after the link, and objects/ too when the write created the shard. The shard directory SHALL be flushed the same way on both paths that keep a held name (the write skipped because the name was found, and the link failing on a name another writer made meanwhile), the writer that made the name having perhaps not flushed it before the row of this one commits. A batch (`PimdirBlobs::stage`) SHALL flush each distinct shard directory once, after its last body, and objects/ once when any shard is new, before its transaction opens: never once per body. A batch SHALL make each temporary durable before its move as `PimdirSourceStore::body_flush` says (`PimdirBodyFlush`): `Each` flushes each as it is written, then moves it; `Deferred` writes up to 256 temporaries, calling the writeback hint on each, then flushes every one and only then moves each, so no name reaches a body before every flush of its group returned. The default on Linux is `Deferred` with `sync_file_range` starting each body's writeback as it is written (`start_writeback`), which took the 517k Enron import's sync from 572 s to 305 s wall on core 12 (`PIMBENCH_FLUSH`, cairn/changes/archive/as-fast-as-notmuch/results-2026-11-21.md), and `Each` elsewhere (src/client/write.rs `every_body_is_flushed_and_moved_before_a_row_names_it`, which fails with a move before its flush). The collector SHALL flush every shard directory it unlinked a file in, then objects/, before it answers, an unlink being durable once its directory is. No test observes a flush: the rule is held by reading src/client/blobs.rs (`put`, `settle`, `flush`, `stage`, `flush_unlinks`). Syncing the file makes its bytes durable and says nothing about the name that reaches them, while the database commit is durable, so without it a crash can leave a committed row pointing at a body that never arrived: the one asymmetry the write order exists to prevent. On macOS std's `sync_all` is `F_FULLFSYNC`; Windows has no directory flush (STORAGE §5).

#### Scenario: Another writer's temporary
- GIVEN a temporary file another writer holds under the body's old shared name
- WHEN a producer stages the same body
- THEN the body lands under its name and the other temporary keeps its bytes (tests/store_rules.rs `a_blob_write_never_takes_another_writers_temporary`)

### Requirement: An unreadable flag set holds no opinion
A `flags` column this crate cannot decode SHALL read as unknown, never as a known-empty set. Malformed JSON is a column written by something whose format this does not share, or a corrupted one, and neither is evidence about the item's markers. Reading it as known-empty makes it an authoritative "this item carries no markers", which the merge takes as one side's opinion: it clears every marker the other side reports and persists the result, so a read failure becomes permanent loss.

### Requirement: A binding never changes handle, and nothing is recorded in its place
A write that resolves an existing `(collection, link_id, source)` to a different handle SHALL be refused with a typed error, leaving the bound handle and every other column untouched. The store SHALL record no trace of the incoming handle.

A binding pins one handle, so a write carrying a second one is either a rebuild (licensed per handle by the drop reason, below) or a source holding two resources whose identities resolved to one key. The second is now the engine's to resolve before it writes, by minting a key for the second copy, so the store's whole obligation is to refuse the collision rather than to describe it. Applying it would repoint the binding from the copy it held to another, which is where the evidence used to die: silently, at the write, before any later rule could act on it.

#### Scenario: A colliding write is refused
- GIVEN a stored binding for an identity
- WHEN a write carries the same `(collection, link_id, source)` under a different handle
- THEN the write fails, the bound handle is unchanged, and no ambiguity is stored

### Requirement: A load by key answers with the rows the source binds
`load` under `PimdirLoadSelection::Links` SHALL return the placements this source binds under the named keys, and SHALL NOT return the `Created` placement the hub projects for an item the source lacks (hub.md, membership propagation). That projection is what the whole-collection load offers the merge so it derives the append; it is no row the source holds, and every verb reading by key asks who holds the key. An upgrade settling a fetched identity against it reads the sibling's copy as this source's holding and mints `dup:<hint>#<handle>` for the resource the source has always held, where SYNC §6 mints only when this source binds the hint under another handle; a copy or a move into the collection mints the same way and pushes a second copy beside the append the offer stages.

#### Scenario: Two sources already holding one card
- GIVEN an item one source has hydrated, and a member of the same identity a second source lists
- WHEN the second source's page names it
- THEN it is linked under the identity itself and binds the shared item, and no key is minted

### Requirement: An unlinked upsert lands on the binding its handle holds
An `UpsertPlacement` carrying no `link_id` SHALL be resolved against the binding its `(collection, source, handle)` holds (`LINK_FOR_HANDLE`) and folded through the hub as that item. One for a handle no binding holds SHALL be refused (`PimdirError::Unnamed`): nothing reaches the store unnamed, every member a listing carries arriving with its meta (STORAGE §14, SYNC §10).

A placement carries no link id because its identity has not been read, not because it has none. A handle the store has already bound has one, and staging a second row for it makes `load` answer with two placements for one handle, which is read one layer up as two items: the upgrade fetches the handle twice and mints a `dup:` key for a copy that does not exist, binding one source handle to two items no sync can converge. The write is ordinary, not exotic: an earlier engine pulled a remote edit of a locally deleted item as an unnamed row of the handle the tombstone still binds (STORAGE §10).

Resolving before the fold is also what puts such an upsert under the identity floor: the rebind guard and the link set a batch folds into both read the placement's link id, and neither sees a placement that has none.

#### Scenario: A bound handle written unnamed stays one item
- GIVEN a handle bound to an item
- WHEN a write upserts a placement for that handle carrying no link id
- THEN it folds into the bound item and the handle answers with one placement

#### Scenario: A handle nothing holds is refused unnamed
- GIVEN a handle no binding holds
- WHEN a write upserts a placement for it carrying no link id
- THEN the write is refused with `PimdirError::Unnamed` and nothing is stored

### Requirement: A minted link id is an ordinary key
The store SHALL persist whatever `link_id` the engine assigns, SHALL NOT parse it, and SHALL NOT re-canonicalise one. A minted key (pimdir STORAGE §9, `dup:<hint>#<handle>`) is subject to every rule a bare key is: `seq` allocation, retention and revival, dedup by object hash, the reader's pages, and the queue.

The key is the store's, the hint is the format's, and the two are only equal by default. A store that treated a prefix as meaning something would make the engine's assignment reversible by accident and would change a `seq` a consumer has already shown.

#### Scenario: Two resources under one hint are two items
- GIVEN a collection holding an item keyed by a bare hint
- WHEN a write upserts a second item keyed `dup:<hint>#<handle>` for the same source under another handle
- THEN both items exist with their own `seq`, their own binding and their own object reference

### Requirement: A store never collects itself
No write SHALL reclaim. `write`, the queue drain, a cancelled action and both
purges maintain the refcounts exactly as before and delete nothing: an object
at refcount zero is unreferenced, not deleted, and its body stays. That is what
lets a consumer index a body in one batch and attach it in a later one, which
STORAGE §14 invites and a sweep at the end of every write silently broke,
taking the bytes with it.

`PimdirStore::collect_garbage` is the collector: it drops the object rows at
refcount zero and unlinks every blob file the index does not name, which is those
rows' own bodies and the orphans a crash left, reporting the rows, the files and
the bytes. It takes the store's staging lock exclusively and runs on an owning
handle, which already holds the owner lock; those two exclude every other
process. The owner lock excludes nothing inside its own process (STORAGE §8),
so the lock registry SHALL carry a per-store `RwLock` the process's writers
hold shared from blob staging through commit, `write` and the drain alike, and
the collector holds exclusively across its row deletion and its file walk.
Together they let it reclaim with no grace window, since no writer is between
a body and its row while it sweeps. It SHALL refuse with `PimdirError::InFlight`
while a verb of this process runs (`run` holds a running count on the lock
registry), never collecting between two chunks of an upgrade (STORAGE §5), and
SHALL run `RECOMPUTE_REFCOUNTS` before `DELETE_GARBAGE_OBJECTS`, trusting no
incremental count.

Every writer of the process SHALL hold that share: `write`, the drain, `PimdirStore::put_item`, which stages its body before `BEGIN IMMEDIATE` and holds the share through its commit as `write` does, and a whole body an owner stages through `PimdirBlobStage::stage_body`. A blob stream an owner opened (`PimdirBlobStage::writer`) SHALL count as a verb in flight until it is committed or dropped. The in-flight count SHALL be read once the collector's locks are held, the staging lock then the writer lock exclusively, in `collect_garbage`, and under the writer lock held exclusively in `evict_before` and `release_before`; and the running count and a stream's count SHALL be raised under the writer lock held shared, so a verb or a stream starting waits a collection out and none starts behind a guard already read. A producer inside its staging window is reported (`Staging`) before a verb in flight is.

The running count SHALL be public: `PimdirSourceStore::running(&self) -> PimdirRunning` raises it and the `PimdirRunning` guard drops it, and `run` holds one for its whole loop. A runner of its own answering an engine through `serve` (neverest's paged loop, an app's JNI runner) SHALL hold one from the first resume to the last, or the collector, `evict_before` and `release_before` are blind to its verb. The guard owns its share of the lock, so the store stays usable mutably while it is held.

The collector owns a file by its position (STORAGE §3, §5): it SHALL unlink a regular file, read by lstat, whose well-formed name begins with the two characters of its shard directory, itself a directory and no link named by two characters of the alphabet, when no row names it; and every period-prefixed regular file, read by lstat, in objects/ and in its shard directories, counted in `PimdirGcReport::temporaries`, its bytes in `bytes` when it was the last name of its content (a temporary left between its link and its unlink is a second name of a whole body). Under the collector's locks no writer of any process holds a temporary, so each is what a writer killed before its own unlink left; a producer inside its window or a stream of the owner still open fails the collection instead (`Staging`, `InFlight`), the temporary left. Anything else under objects/ it SHALL leave in place and report in `PimdirGcReport::strays` (a `PimdirBlobStray`: a link, a period-prefixed one included, or any other name or position); `PimdirBlobs::scan` lists on the same rule, a temporary as a stray of kind `Temporary`, `pimdir check` prints the strays, naming `pimdir gc` for the temporary ones, and `pimdir gc` counts what it unlinked and what it left. It never walks quarantine/ nor local/ (STORAGE §3, §5 steps 3 to 5, as the standard states them since draft 10's third batch).

Unreferenced objects accumulate until someone collects. A consumer that wants
that bounded schedules the verb.

#### Scenario: What is no body is left
- GIVEN an orphan body, a well-formed name in another shard, a body at the two-level path, a directory under a body's name, a shard named off the alphabet, a temporary, and links as a body and as a shard
- WHEN the collector runs
- THEN the orphan and the temporary are unlinked and every other entry is left and reported (tests/blob_store.rs `the_collector_leaves_what_is_no_body_and_reports_it`, `the_collector_leaves_a_link`)

#### Scenario: A temporary a crash left, and one a writer holds
- GIVEN a second name of a pinned body under a writer's temporary name in its shard, a part of a body under a temporary name in objects/, a directory and a link under period-prefixed names
- WHEN the collector runs
- THEN the two files are unlinked and counted, the body read whole after, the directory and the link left, and a scan finds no temporary (tests/blob_store.rs `the_collector_unlinks_the_temporaries_a_crash_left`)
- GIVEN a producer's stream open, then a stream of the owner open
- WHEN the collector runs
- THEN it fails as `Staging`, then as `InFlight`, the temporary in place each time, and both streams commit (tests/blob_store.rs `a_live_writer_keeps_its_temporary`)

#### Scenario: A verb starting while the collector waits
- GIVEN a write of the process open, a collector waiting for it, and a verb that starts then and stages a body no row names yet
- WHEN the write ends
- THEN the collection ran before the verb or refused as `InFlight`, and the body is still there (src/client.rs `a_verb_starting_while_the_collector_waits_keeps_its_body`; with the guard read before the locks the body was swept)

#### Scenario: A runner of its own holds the guard
- GIVEN a `PimdirSourceStore::running` guard held and a body stored that no row names
- WHEN the collector runs on that handle and on another of the process, and `evict_before` and `release_before` run
- THEN each refuses as `InFlight` and the body stays; once the guard drops the collector reclaims it (tests/gc.rs `a_running_guard_keeps_the_collector_out`)

### Requirement: The store repairs what it can recompute
`recompute_refcounts` SHALL settle every object's count from the six columns that pin one (STORAGE §5, §7), `bindings.shared_object` among them, returning how many disagreed, and `clear_dangling_bindings` SHALL delete the bindings whose item is gone, returning how many. Both recover a fact the store already holds. `refcount_drift` compares the stored counts with the same six columns.

Every other dangling row stays reported and untouched: an item whose object row is missing is still the item, and a queue row whose body is missing is still an intent somebody expressed, so deleting either would destroy data rather than repair it.

### Requirement: A superseded handle licenses its own rebind
A write batch dropping a handle with `PimdirDropReason::Superseded` or `Rekeyed` SHALL let the binding holding it move to whatever handle the same batch upserts for that identity, by deleting the binding and inserting the new one (STORAGE §10, §12). A batch dropping a handle as `Deleted`, or not dropping it at all, SHALL keep the bound handle and **refuse the write**. A batch carrying a `Rekeyed` drop SHALL bump the collection's generation in the same transaction, the engine emitting no op for it.

The two are indistinguishable from the rows: a rebuilt spine and a source reporting one identity under a second handle produce the same before and after, and only the drop's reason separates them. Reading a rebuild as a collision refuses every write of a renumbered collection, under handles the server has just voided.

The licence SHALL be per handle rather than per batch, so a rebuild carrying a genuine second copy of an identity still refuses that one and the floor stays intact inside the one operation that legitimately repoints.

#### Scenario: A renumbered collection is not a duplicated one
- GIVEN a binding on a handle a rekey batch supersedes
- WHEN the batch drops it and upserts the item under a new handle
- THEN the binding follows the new handle and projects `Clean`

### Requirement: A body is written before its transaction opens
A write SHALL land the bodies its batch carries in the blob store before opening
the transaction that indexes them (STORAGE §14). A body is content-addressed and
immutable, so writing it early can only produce a file some later batch produces
identically, and the worst a crash between the two leaves is an orphan for the
collector; inside the transaction the same write holds SQLite's single writer
lock across a file write, two `fsync`s and a rename, serialising every other
writer behind an I/O path that touches no database page.

What keeps a collector out of the window this opens is the writer's lock (SPEC
§8), not the file's age. A caller that cannot stage ahead, the queue drain
building its ops inside the transaction that claims the row, MAY write inside
it: the blob write is idempotent, so the batch may re-offer a body at the cost of
one existence check.

### Requirement: The collector asks about the file in front of it
The collector SHALL resolve each blob file against the index with a point lookup
on the primary key (`OBJECT_EXISTS`), never by reading every hash into memory
first: a store of the size STORAGE §1 promises holds hundreds of thousands of them,
and the question is always about one file. `LIST_OBJECT_HASHES` remains for the
diagnosis that visits every row anyway.

### Requirement: A purge releases the pins the delete reported
`PURGE_ITEM` and `PURGE_RETAINED_BEFORE` SHALL return each removed row's
`object_hash` and `conflict_object`, and the caller SHALL settle them with
`RELEASE_PINS` in the same transaction. The pins have to be released by whoever
deletes the rows, and reading them beforehand visits every swept row twice for an
answer the delete already has.

### Requirement: Releasing the owner role and retaking it is one operation
The process-wide owner lock SHALL be released and reacquired under one critical
section: the registry owns the locked file description and closes it as the last
handle goes, rather than tracking a weak reference while each handle holds its
own.

A strong count reaches zero before the description it named is closed, so a
registry that let the two be observed apart would have the next handle open a
second description and `flock` itself out of its own store, reporting `Owned`
with no other process in it (STORAGE §8).

#### Scenario: Handing the role over inside one process
- GIVEN a store whose owner handles are taken and dropped concurrently
- WHEN a handle is taken as the last one is being released
- THEN it shares the role, and no acquisition reports the store owned

### Requirement: A conflict body is pinned
An object referenced by a binding's `conflict_object` SHALL be reachable, and
SHALL NOT be collected while the binding stays conflicted. The pin SHALL be
released when the conflict resolves, so a resolved conflict's body is collected
like any other unreferenced object.

A conflict is resolved by a person, and the interval between the run that found
it and the moment that person sits down is the whole point of persisting it. An
unpinned body does not survive that interval, and its loss is silent: the
resolver finds a revision naming a body that is gone, and can only fall back on
asking the remote, which is the dependency the column exists to remove.

#### Scenario: A conflict body outlives a collection
- GIVEN a conflicted binding whose diverging body is stored
- WHEN the collector runs
- THEN the body is still readable

#### Scenario: Resolving releases the pin
- GIVEN the same binding, then resolved
- WHEN the collector runs
- THEN the body is collected like any other unreferenced object

### Requirement: Conflicted bindings are listable
The store SHALL answer for the conflicted bindings of an account without paging
its collections, naming each one's collection, handle and link id, and the
hashes of its base, local and diverging bodies.

The flag is written and read back with its row today and never filtered on, so
the question "what is waiting for a decision" costs a full scan. A run reports
that count on every invocation and a listing command asks it directly, so it is
a question the store answers rather than one its callers assemble.

#### Scenario: Only the conflicted rows come back
- GIVEN a store holding conflicted and ordinary bindings across two collections
- WHEN its conflicted bindings are listed
- THEN every conflicted one is named with its three hashes, and no other row appears

### Requirement: A binding persists what it last agreed with the hub on
The `bindings` table SHALL carry `shared_object`, round-tripped through `PimdirBinding`: the hub's shared body this source last reconciled against, which is the base of the cross-source merge. It is meaningful on every binding, conflicted or not, and `NULL` only until the source has folded once, where the sync base stands in for it.

This is the second base, for the second axis, and the store MUST keep both. `base_object` is what the source last agreed with its own **remote** and only a sync moves it, which is what keeps a pending push derivable; `shared_object` is what it last agreed with the **hub** and every live absorb moves it. Read one as the other and a source disagrees with itself: its own unpushed edit leaves the sync base behind the shared body exactly as another source folding in does, so the next edit is filed as a cross-source conflict and dropped.

`shared_object` SHALL reference `objects(hash)` and be pinned as `base_object` is (STORAGE §5): counted in the write path's refcount diff, in `recompute_refcounts` and in the collector's reachability, released when the binding agrees with another body, and released by `release_bases_before` with the item's own body. It is the common ancestor a merge reads, so it outlives the item's own body until the binding reconciles against what replaced it.

#### Scenario: The agreement point survives a reopen
- GIVEN an ordinary unconflicted binding written by a sync
- WHEN it is read back after a restart
- THEN it carries the shared body the reconcile settled on

#### Scenario: A conflicted binding carries one too
- GIVEN a binding whose own remote diverged from it
- WHEN it is read back
- THEN its agreement point is there beside the conflict, the flag gating only the conflict pair

#### Scenario: A second offline edit across a restart is not a conflict
- GIVEN a store whose single source edited an item offline, with the push still pending
- WHEN the store is reopened and a second offline edit is absorbed
- THEN the hub adopts it and the item holds the second body

#### Scenario: The agreement point pins its body
- GIVEN a source whose agreement point is the only pointer at a body
- WHEN the collector runs, then the source agrees with another body and the collector runs again
- THEN the first run keeps the body readable, the second takes it (tests/shared_object_pin.rs)

### Requirement: A summary and its addresses are written with the item
A named placement carries its `PimdirSummary` (STORAGE Annex A), and the write SHALL persist it as the item's one `summary` row, its `component` naming the variant and every column another component owns `NULL`, and its `summary_value` rows, in the item's transaction, only when it moved (`write::write_summary`): the batch's load reads the summaries and lists of the link ids it names (`load_summaries_by_link` and `load_values_by_link`, or `load_summaries` and `load_values_by_collection` over a whole collection), the diff compares them, and a summary that moved under unmoved item columns runs `stamp_item` so the change feed sees it (STORAGE §4.5). One statement writes every variant (`upsert_summary`), so a calendar resource whose body changes component, or a body of an undeclared collection changing kind, replaces its row in place. The lists are replaced as a set (`replace_values`, then one `insert_value` per value). An event, task or journal whose body derives no summary any more loses its row (`delete_summary`) and every list; a mail, contact or file row never leaves its item, only its addresses going when the placement carries no summary.

### Requirement: The change feed is the triggers'
`items.changed` and `collections.changed` SHALL be stamped by the canonical triggers and never bound by a writer: `STAMP_ITEM` requests a stamp (`changed = -1`) the trigger draws, and a rename restamps the collection's items. A purge counts in `store_meta.purges`. The reader SHALL expose `change_cursor`, `items_changed_since` and `collections_changed_since` (STORAGE §4.5); `PimdirChangeCursor::changed` is the last stamp drawn, so a consumer resuming from it misses nothing and repeats nothing.

### Requirement: The refcount floor is a constraint
`objects.refcount` SHALL carry `CHECK (refcount >= 0)`, so a double release fails at the statement that caused it (STORAGE §7).

### Requirement: The queue derives summaries from bodies
A queued `add` or `update` SHALL carry no summary: the drain reads the body the producer wrote and derives the key, the summary and the sort key under Annex A for the collection's declared kind, parking an `add` that names no link id and derives none.

A body an `add` or `update` names that the blob store lacks, or whose file does not hash to its name, SHALL fail the row as a failure of the environment (`PimdirError::Io`, `NotFound` for a missing body, `InvalidData` for one failing its name), never apply it: its attempts are bumped and it stays pending, then parks past `MAX_ATTEMPTS` (pimdir STORAGE §15.2). Once the row's transaction rolled back, the drain moves a body failing its name into quarantine/ (`PimdirStore::quarantine`), left for the next read when a producer holds the staging lock shared, so the next write of that body lands anew (STORAGE §7).

#### Scenario: A body unlinked after its enqueue
- GIVEN a queued `add` whose blob was unlinked after the enqueue
- WHEN the owner drains `MAX_ATTEMPTS` times
- THEN each drain but the last counts it `retried`, the last parks it with the error naming the body, and no item was created (tests/queue.rs `a_queued_add_missing_its_body_is_retried_then_parked`, and `a_queued_update_missing_its_body_is_retried_then_parked` for an `update`)

#### Scenario: A body failing its name
- GIVEN a queued `add` whose blob had a byte flipped
- WHEN the owner drains, the producer stages the body again, and the owner drains again
- THEN `get` answers none, the first drain retries and moves the file into quarantine/, never unlinking it, and the second applies the add (tests/store_rules.rs `a_body_failing_its_name_is_no_body_and_the_owner_quarantines_it`)

### Requirement: A malformed payload is parked
`codec::action_from_payload` SHALL read each action and intent at `v: 1` exactly as its schema under payloads/ types it (STORAGE §15.3, Annex B.2): no member its version does not define (`PimdirActionError::UnknownField`), every member it requires (`MissingField`: an `add`'s `flags` and `object`, a `set-flags`' `flags`, an intent's `source`), each of its type and rule (`Invalid`): `seq` an integer from 1, a body an object name (§5), a flag set an array of distinct flags of printable ASCII, a `key`, `id`, `collection`, `addr` or `label` non-empty, a `set-performer`'s capability of Annex B's grammar (`capability::is_name`), `rcpts` non-empty, `partstat` one of `ACCEPTED`, `TENTATIVE`, `DECLINED`, an intent's item named by exactly one of `seq` and `link_id`. An intent is read by its type in `intent` and kept as `PimdirAction::Unknown`. A payload is judged one of three (`codec::payload_outcome`, `PimdirPayloadOutcome`; STORAGE §15.3): `Unknown` when its kind is none this crate holds a schema for, an application's own included and whatever its payload holds, or its `v` is an integer other than 1 for a kind it knows, read no further and kept verbatim as `PimdirAction::Unknown`, never an error; else `Valid` or `Malformed` as its schema says. A payload of a known kind stating no `v`, or one that is no integer (a string, a fraction, a boolean, `null`), SHALL be `Malformed`, refused as `PimdirActionError::UnknownVersion(None)`: it states no version an owner could come to know, and a row waiting on it would wait for ever. An integer is one as JSON writes it, digits with neither a fraction nor an exponent (STORAGE §15.3, storage-draft-11; RFC 8259 §6), which is what serde_json reads as one: `1.0` and `1e0`, floats to it, are malformed, where a JSON Schema validator takes both for the integer 1 (the two cases of vectors/payloads.json, each handed to the codec as the file writes it; src/codec.rs `a_known_action_stating_no_usable_version_is_malformed`). An integer of more digits than a `u64` holds is a float to serde_json too, so malformed here, where the text has an integer other than 1 unknown; no case states one. `UnknownVersion(Some(v))` is answered by an intent's own type alone, which refuses a payload at another version rather than read it as `v` 1. A `set-flags` MAY state `base`, a flag set, and a `remove` `if_match`, an object name, and `resolves`, a non-empty array of distinct object names (`PimdirAction::SetFlags::base`, `PimdirAction::Remove::if_match` and `::resolves`).

The producer SHALL encode the action and read its payload back before anything is written, refusing a malformed one as `PimdirError::Action` (`action-malformed`) naming the member: an `add` without its `object` and a flag set never read are refused there; `replace_action` refuses the change it would enqueue the same way. The drain SHALL park a malformed row, the error naming the member, never applying it in part nor ignoring a member, an intent's included, which an intent's performer reads with the same types.

#### Scenario: Refused at the enqueue, parked at the drain
- GIVEN a bodiless `add`, a `set-flags` of an unknown set and a `submit` holding `bcc`, then rows queued by hand: a `set-flags` holding `note`, a `remove` of `seq` 0 and a `submit` naming no `source`
- WHEN a producer enqueues the first three and the owner drains the rest
- THEN the producer refuses each naming `object`, `flags` and `bcc`, queueing nothing, and the drain parks all three naming `note`, `seq` and `source`, the item's flags unchanged (tests/queue.rs `a_malformed_payload_is_refused_at_the_enqueue_and_parked_by_the_drain`; the 34 payloads of vectors/payloads.json through tests/payloads.rs, the codec and the intent types agreeing on each)

### Requirement: A queued body is read from its row
The drain SHALL read a queued body from `queue.object_hash`, never building a path from the payload, and SHALL park a row whose payload's `object` (an `add`'s, an `update`'s) is not that column's value, the column `NULL` included, naming both, after its claim and before its gate (STORAGE §15.3).

#### Scenario: A payload restating another body
- GIVEN a queued `add` whose payload was rewritten to name another stored body
- WHEN the owner drains
- THEN the row parks naming both bodies and no item is created (tests/blob_store.rs `a_payload_restating_another_body_parks`)

### Requirement: A load derives a tombstone's destination and reads its sync state
`load` SHALL set a `Tombstone` placement's origin to the collection `DESTINATION_FOR_LINK` names, the same source's base-less binding of the same link id elsewhere, under the tombstone's own handle, so the engine derives `Remove { to }` from it (SYNC §3); a `Created` placement's origin stays `ORIGIN_FOR_LINK`'s. Both are derived from the bindings and never stored, so they read the same after a reopen and under every scope. Every scope SHALL read the source's checkpoint with its coverage (`LOAD_CHECKPOINT`) and its round under way (`LOAD_ROUND`), and an `All` scope while a round is open the bindings it has not stamped in its scope (`LIST_UNSTAMPED_BINDINGS`, STORAGE §14).

#### Scenario: A staged move survives a reopen
- GIVEN a move staged as a target create and a source tombstone
- WHEN the store is reopened and the source loaded
- THEN the tombstone carries the target as its destination and the create the source as its origin

### Requirement: A handle names one item per source
`bindings_by_handle` is unique (STORAGE §4.3). `write` SHALL resolve every upserted handle with `LINK_FOR_HANDLE`, and a handle bound to a different link id than the upsert carries SHALL retire that binding first, in the same transaction, exactly as a `Deleted` drop of the handle would: `delete_binding`, the item retained when it was its last binding, purged when `held_elsewhere` says the identity moved (STORAGE §10, §11). A `hash:` key changing under one DAV resource is the case: the old item is retained, the new one is ordinary. The diff SHALL release every binding it removes, every item's, before it inserts any, so a handle moving between two items in one batch leaves before it arrives. The refusal of a binding resolved to another handle is unchanged.

#### Scenario: A UID-less card is edited on its server
- GIVEN a handle bound to a `hash:` key
- WHEN a write upserts the same handle under the key of the new bytes
- THEN the old item is retained with no binding, the new one is live under its own `seq`, and the handle projects one placement

### Requirement: The collection-id type is one
Every read and write taking a collection SHALL take `impl AsRef<str>`, `PimdirCollectionId` implementing `AsRef<str>`, so a caller passes a `&str`, a `String` or the id type alike and no two methods spell the parameter apart. The address reads (`address_placements`, `domain_placements`) SHALL skip a row under a role the format lacks, never map it to `from`. `address_placements` SHALL answer a page, once per placement and role, newest first, after a `PimdirAddressCursor` (`(sort_key, seq, collection, role)`, `PimdirAddressPlacement::cursor`) and at most `limit` long (`list_address_placements`, STORAGE §14.1); a query client compiles an address term over every page at once, binding the canonical statement unbounded (`LIMIT -1`). Every single-statement owner write (`ensure_collection`, `set_collection_account`, `set_collection_conflict`, `set_sort_key`, `rename_collection`, `fail_action`, `recompute_refcounts`, `clear_dangling_bindings`) SHALL map SQLITE_BUSY and SQLITE_LOCKED to `PimdirError::Busy` as a transaction does. `read_hub` SHALL propagate a failure to serialise its link ids, never read the whole collection in its place.

### Requirement: A refused delete is decided beside the collection's sources
`PimdirSourceStore::sync` SHALL set `PimdirSyncParams::beside_others` to the answer of `COLLECTION_SOURCES`, the union of the collection's `sources` rows and its bindings' sources, this handle's own left out (SYNC §5): a checkpoint counts, since a source whose remote dropped its last member holds no binding and still syncs the collection. There is no configured delete policy.

### Requirement: Conflicted items are listable
`list_item_conflicts(account)` SHALL run `LIST_CONFLICTED_ITEMS` (STORAGE §14.1) and answer each item's collection, link id, `seq`, shared body and diverging body, so a consumer finds what waits for a cross-source decision without paging its collections.

### Requirement: A lookup answers every holder with its witnesses
`lookup_objects` SHALL answer, by link id, a `PimdirHeldObject` per row of the handle's account holding a body under the key, once per distinct answer: the body's hash and size and the `subject`, `date` and `sender` the row's mail summary states, the three `None` for a row holding none (`LOOKUP_OBJECTS`, STORAGE §14), the witnesses the upgrade links against (SYNC §6, [upgrade](upgrade.md)), and only bodies it read whole.

#### Scenario: Three holders of one key
- tests/another_message.rs `a_lookup_answers_each_holder_with_its_witnesses`

### Requirement: The agreement guards a hint across collections
A message's hint another collection of its account holds names one message only where the two rows agree on `subject`, `date` and `sender`, byte for byte, `NULL` matching `NULL`, a row holding no summary agreeing with no message (STORAGE §9). The write SHALL so share a message's `seq` only with a row agreeing with the summary being written, the lowest among several, and draw its own otherwise: `seq_for_link_any` is bound with the three from the upsert's mail summary, an empty date as `NULL`, and with `NULL` for another kind or a message carrying no summary (§9.1, vectors/sync/148). A retiring row holding no body SHALL be purged at once only for a live holder that agrees with it, and retained otherwise: `held_elsewhere`, its parameters unchanged, reads both rows' summaries itself (§11.1, vectors/sync/149). A row of another kind agrees with anything.

#### Scenario: Another message reusing the id, and a row with no summary
- tests/another_message.rs `a_message_shares_a_seq_across_mailboxes_only_with_a_row_it_agrees_with`, `a_bodiless_row_is_held_elsewhere_only_by_a_row_that_agrees`

### Requirement: The schema check covers the triggers
The open contract SHALL compare every table, index and trigger the store declares with the ones the canonical migrations create in an empty in-memory database, by their `sqlite_schema` text with `--` comments dropped and whitespace collapsed, and refuse a store naming `storage-v1` whose text differs, whose object one side lacks, or whose `user_version` is not 1, as `PimdirError::Damaged { object }` (`store-corrupt`), naming the first object found or `user_version`: drafts being exact, no difference is an earlier draft's (STORAGE §4.2), and the change feed and the collector's counts being the triggers', a store lacking one corrupts silently. `PimdirError::Stale` (`store-stale`) and `PimdirNotCurrent::Shape` are gone.

#### Scenario: A damaged draft-09 store
- tests/stale_store.rs: a table dropped, a column dropped and an extra index, each refused by every profile naming it, pimdir.db unchanged; both stamps at 2, refused naming `user_version`

### Requirement: SQLite is bundled unless `vendored` is turned off
The `client` feature SHALL take `rusqlite` with no features of its own. A `vendored` feature, on by default since 0.5.1, SHALL forward to `rusqlite/bundled`, so `cargo install io-pimdir --features cli` builds SQLite from source and needs none on the machine, mirroring what `vendored` does for OpenSSL across the org. A consumer building with `--no-default-features` and without `vendored` SHALL link the SQLite the machine provides through pkg-config, as the Nix builds do, so a store this crate writes is the one the system's `sqlite3` reads; CI proves that link on its own (`cargo test --no-default-features --features cli`). No other feature SHALL imply either choice.

### Requirement: A collection's name is a label, never an address
`collections.name` SHALL be writable independently of `collections.id`: `set_collection_name(collection, name)` moves the label and touches neither the id every foreign key cascades on, the declared kind, nor the account. An owner namespacing its ids SHALL record the bare name there, since the separator is its own convention and a reader cannot strip one it does not know. Nothing keys on the column, so moving it costs a label and never a re-sync; it is observable, so the collection takes a new `changed` stamp and a reader on the feed re-renders.

### Requirement: A producer's enqueue is gated on the declared capabilities
The producer's gate is advice the crate follows (STORAGE §15.6: a producer SHOULD gate, the owner's backstop decides). `PimdirProducer::enqueue` SHALL refuse with `PimdirError::Unsupported`, naming capability, source and detail, an action a declared source concerned does not support (pimdir STORAGE §15.6, Annex B.1), reading a calendar write's new and current resources from the blob store for scheduling, occurrence changes and online meetings; an undeclared source gates nothing. A flag names its capability ignoring ASCII case; a change of `$Important` or `$Junk` needs `capability::MAIL_FLAGS_IMPORTANT` or `MAIL_FLAGS_JUNK`, read only where a row states it as `calendar.component.vtodo` is and so in no declaration list: `capability::gating` reads the source's row for it, `none` included, and `mail.flags.keywords` from a source stating none, the refusal naming the capability it read (Annex B.1; src/capability.rs `important_reads_its_own_row_else_the_keywords_one`). `PimdirProducer::check` SHALL run the same gate without enqueueing and answer the partial supports, whose detail a producer shows. An intent's performer is resolved by its producer (`performer`, `NoPerformer` or `Ambiguous` once the account has declared anything) and written into its payload, which requires it.

#### Scenario: A scheduled event on a source that notifies nobody
- **GIVEN** a calendar source declaring `calendar.scheduling` `none`
- **WHEN** a producer enqueues an event naming an attendee with no `SCHEDULE-AGENT`
- **THEN** it is refused with `calendar.scheduling`, and the same event as `summary::calendar::unschedule` writes it is queued (tests/capabilities.rs `a_scheduled_event_needs_a_source_that_notifies`)

### Requirement: A pending create is withdrawn whatever its source may delete
The gate SHALL leave out of an item's sources, for a `remove`, a `move` or a `copy`, a source binding the item as a pending create alone, `held` 0 in `load_item_capabilities` (pimdir STORAGE §15.6): the remove withdraws the create and pushes nothing, so neither the source's remove nor its move is read, nor a scheduled resource's `calendar.scheduling`; a move or a copy asks that source, when it syncs the target, what an `add` carrying the item's flags needs there, as every source of the target binding nothing of the item. A `set-flags` and an `update` read every source binding the item, what they change riding on the add. A delivered create is held. `PimdirReader::item_capabilities` still answers every source binding the item.

#### Scenario: A message its server refused, deleted while deletes are off
- GIVEN a message added to INBOX, applied by the drain as a pending create of graph, graph syncing Archive and declaring `mail.message.remove` and `mail.message.move` `none`
- WHEN a producer checks a remove of it and enqueues a move of it to Archive, and the owner drains
- THEN both pass, the drain applies the move and parks nothing, while a remove and a move of a message graph holds are refused naming the capability (tests/capabilities.rs `a_pending_create_is_withdrawn_whatever_its_source_may_delete`)

### Requirement: Accepting that nobody is notified is written into the resource
`summary::calendar::unschedule(body)` SHALL write `SCHEDULE-AGENT=NONE` on every `ORGANIZER` and `ATTENDEE` lacking `SCHEDULE-AGENT=CLIENT` or `NONE` of every component naming an `ATTENDEE` (a child of the root, time zones aside, as `scheduled` reads them), replacing any other agent the line states, folding a rewritten line at 75 octets and keeping every other line byte for byte, so `scheduled` reads the result false and the gate and the backstop read one answer (STORAGE Annex B.1). It is how a producer records the user's acceptance that nobody is notified, never a flag of its own; the crate holds no other acceptance.

#### Scenario: An invitation nobody is told about
- src/summary/calendar.rs `an_unscheduled_resource_is_scheduled_no_more`: an organizer with a quoted colon, a server agent replaced, a folded attendee, one marked `CLIENT`, a long line folded, an alarm's attendee and an organizer-only override untouched; a second pass changes nothing

### Requirement: A resource the user did not write is queued without its instructions
`summary::strip_instructions(body)` SHALL remove every property `X-PIMDIR-` names (any case, any group, its folds included) from a vCard or iCalendar resource, keeping every other line byte for byte. `PimdirProducer::enqueue_with_body(collection, body, action)`, the default enqueue of a body, SHALL strip a calendar or address-book body so before it runs, the action built from the stripped body's hash, and queue a body of another kind whole (STORAGE §18). `PimdirProducer::enqueue_user_body` SHALL queue the body whole, for a resource the user wrote as it stands or whose instructions they asked for. `stage_body` and `enqueue` take the body as given. The crate's own enqueues (a restore of a retained item, a tag's flags, a performer's replacing `add`) carry no resource from elsewhere.

#### Scenario: An invitation asking for an online meeting
- GIVEN a source declaring `calendar.online-meeting` `none`
- WHEN a producer enqueues an event carrying `X-PIMDIR-ONLINE-MEETING:TRUE` through `enqueue_user_body`, then through `enqueue_with_body`
- THEN the first is refused and the second queued without the property (tests/capabilities.rs `a_resource_is_queued_without_its_instructions_unless_the_user_asks`, src/summary.rs `an_instruction_is_stripped_whole_and_nothing_else`)

### Requirement: The drain parks what a declared source does not support
The owner's backstop is authoritative, whatever a producer checked (STORAGE §15.6). The drain SHALL run the gate again before applying an action, reading the same rows, `calendar.component.vtodo` included, and park one a declared source concerned does not support, the capability and the source named in the error, and SHALL apply `set-performer` as `set_performer` or `delete_performer` for the account of its anchor. An Annex B.2 intent whose `source` declares something but not the intent's capability at its anchor, or not the option its payload asks for beside it (`mail.submit.copy`, `calendar.reply.occurrence`, `calendar.cancel.occurrence`), SHALL be parked the same way; one whose source declares nothing is not this owner's (STORAGE §15.2) and SHALL be skipped for its performer.

#### Scenario: An intent its source cannot perform
- GIVEN a `submit` naming smtp and one naming graph with a `copy`, queued before the account declared anything, then smtp declaring `mail.submit` `none` and graph `mail.submit.copy` `none`, and a `submit` naming fax, which declares nothing
- WHEN the owner drains
- THEN the first two park, `Source smtp does not support mail.submit` and `Source graph does not support mail.submit.copy`, and the third is skipped (tests/capabilities.rs `the_owner_parks_an_intent_its_source_does_not_declare`)

### Requirement: An intent's candidates are read at its anchor
The candidates of an intent SHALL be the account's sources whose row at the anchor collection, its own or else the source-wide one, has some support (`list_capability_sources`). With several, the performer is the latest `set-performer` still queued for the account and capability, else the recorded one, while it is a candidate.

### Requirement: A performed intent is replaced by the change it leaves
`PimdirStore::replace_action` SHALL enqueue the change, pin its body, then cancel the intent, record its receipt with no `seq` and release the intent's pin, in one transaction, enqueueing nothing when the intent is gone (STORAGE §15.5).

### Requirement: A collection-create is anchored on its parent and needs a declared performer
The gate SHALL read a `collection-create` payload strictly (`PimdirCollectionCreate::from_payload`: `v: 1`, the performing `source`, a non-blank `name` without control characters, an optional `parent`; pimdir Annex B.2), refuse one naming a `parent` other than the collection it is enqueued on, or anchored on a collection of no declared kind, with `PimdirActionError::Invalid`, and refuse it with `NoPerformer` on an account whose sources declare nothing, whose owner would skip it for ever. `PimdirProducer::enqueue_collection_create` SHALL anchor it on its parent, else on the collection given, resolve the performer as `performer` does and write it into the payload. `collection.create` SHALL be in the declaration list of every domain.

#### Scenario: A parent that refuses children
- **GIVEN** a mail source declaring `collection.create` `full` and `none` on Archive
- **WHEN** a producer asks for a collection under Archive, then at the top level anchored on INBOX
- **THEN** the first is `NoPerformer` and the second is queued naming the source

### Requirement: A collection-rename or collection-delete is anchored on its collection
The gate SHALL read a `collection-rename` payload strictly (`PimdirCollectionRename::from_payload`: `v: 1`, the performing `source`, a non-blank `name` without control characters) and a `collection-delete` one (`PimdirCollectionDelete::from_payload`: `v: 1`, the performing `source`), each refusing any other member, the collection addressed being the one the row is queued on and never restated (pimdir Annex B.2), and SHALL refuse either with `NoPerformer` on an account whose sources declare nothing. `PimdirProducer::enqueue_collection_rename(collection, name, chosen)` and `enqueue_collection_delete(collection, chosen)` SHALL resolve the performer at `collection`, `collection.rename` or `collection.delete`, write it into the payload and queue the row on `collection`. Both capabilities SHALL be in the declaration list of every domain. Performing them is the owner's (neverest), not this crate's.

#### Scenario: A fixed inbox
- **GIVEN** a mail source declaring every capability `full`, and `collection.rename` and `collection.delete` `none` on INBOX
- **WHEN** a producer renames and deletes Archive, then INBOX
- **THEN** both Archive rows are queued on Archive naming the source, both INBOX ones are `NoPerformer`, and a rename payload restating its collection or lacking a name is refused (tests/capabilities.rs `a_collection_is_renamed_and_deleted_on_itself_by_a_source_declaring_it`, `a_collection_rename_or_delete_needs_a_declared_source`)

### Requirement: An occurrence is gated beside its intent
A `calendar-reply` or `calendar-cancel` naming `recurrence_id` SHALL be refused with `PimdirActionError::Invalid` unless the value is `YYYYMMDD` or `YYYYMMDDTHHMMSS[Z]`, with `Unsupported` unless its performer declares `calendar.reply.occurrence` or `calendar.cancel.occurrence` at the anchor, and with `Unsupported` on an account whose sources declare nothing, whose owner would answer or cancel the whole series. Without the field the intent is gated as before. `PimdirInvitation` SHALL build and read both payloads.

### Requirement: An applied row leaves a receipt a producer follows
The drain SHALL record a receipt (`record_receipt`) in the transaction applying a row, `seq` the item the row acted on: the item a `set-flags`, a `set-property`, an `update` or a `remove` names, when the store holds it before the apply (a remove of an item already gone names none), the item an `add` created (`seq_by_link` on the key it staged), and the one a `move` or a `copy` left in its target (`seq_by_link` there), `None` for `set-performer`; and SHALL prune the receipts older than `RECEIPT_DAYS`, seven, once its pass is done, never before it reads the pending list, `prune_receipts` keeping a receipt while a refusal stands on its item (STORAGE §15.2, §15.4). `action_status(id)`, on the producer and the reader, SHALL answer `Pending`, `Parked` with its error, `Applied` with the receipt (an acknowledged or replaced intent included), or `Unknown` for a row withdrawn by request or applied before its receipt was pruned. `PimdirActionStatus::Applied::collection` is an `Option`: the collection the row was queued on, following its rename, `None` once that collection is gone, the receipt outliving it (STORAGE §15.4). `pimdir queue status` prints such an action as applied on a collection deleted since, its JSON `collection` `null`.

`PimdirActionStatus::Applied::refusals` SHALL hold the refusals standing on that item (`load_receipt_refusals`, STORAGE §15.4), each a `PimdirReceiptRefusal { collection, source, reason, refused_at }`, empty when none: a row applied and refused by a source, which a frontend shows with the reason and offers the item's own actions for, never a retry of the row. `PimdirReader::receipt_refusals(id)` SHALL read the same, and `PimdirReader::refusals(collection)` every refusal of a collection (`list_refusals`), each a `PimdirRefusalRow { seq, source, handle, reason, key, refused_at }`.

#### Scenario: A refused add read from its receipt
- **GIVEN** an applied `add` whose create a source refused, the reason carrying a URL's userinfo
- **WHEN** the producer reads its status, its receipt older than a week and the drain pruning
- **THEN** it is `Applied` with one refusal, the reason scrubbed, and the receipt is kept until the refusal is cleared, then pruned (tests/receipts.rs `a_refusal_shows_on_the_receipt_and_keeps_it_until_cleared`, which failed to build on the old crate: no refusals, no `RefusePlacement`)

#### Scenario: A flag change and a move name their item
- **GIVEN** a draft drained into Drafts
- **WHEN** a `set-flags` on it, then a `move` of it into INBOX, are drained
- **THEN** the first receipt names the draft's `seq`, the second the item in INBOX (tests/receipts.rs `every_receipt_names_the_item_its_row_acted_on`)

#### Scenario: The collection of an applied add is deleted
- **GIVEN** an `add` drained into a collection, its receipt naming the item it created
- **WHEN** the collection is deleted
- **THEN** `action_status(id)` is still `Applied`, with no collection and the same `seq`, never `Unknown` (tests/receipts.rs `a_receipt_outlives_its_collection_and_names_none`)

#### Scenario: A draft saved offline
- **GIVEN** a producer that enqueued an `add` and kept the id
- **WHEN** the owner drains
- **THEN** `action_status(id)` is `Applied` with the `seq` of the new item, and a second `add` of the same key reads `Parked`

### Requirement: A collection keeps the role its source states
`PimdirStore::set_collection_role(collection, role)` SHALL set or clear `collections.role` on a declared collection (pimdir STORAGE §14), the old holder of the role in the account losing it in the same statement (`collections_role_moves`), both collections stamped in the feed. The column is an open vocabulary no constraint checks (§13): the owner SHALL refuse a role outside its collection's kind vocabulary (`collection::role_of_kind`) as `PimdirError::Role { collection, role }` (code `collection-role`), and a reader SHALL read a role it does not know, or one of another kind's, as `None`. `PimdirCollection::role` SHALL carry it on `list_collections` and `list_collections_by_account`; a reader of a store its owner has not reconciled SHALL read every role as `None` when the column is absent.

#### Scenario: A server moves its Sent folder
- **GIVEN** `imap/Sent` holding `sent`
- **WHEN** the owner sets `sent` on `imap/Sent Items`
- **THEN** `imap/Sent` holds no role, `imap/Sent Items` holds `sent`, and both are above the reader's cursor

### Requirement: A collection keeps the parent and presentation its source states
`PimdirStore::set_collection_parent(collection, parent)` SHALL set or clear `collections.parent` through `set_collection_parent` (pimdir STORAGE §14), the hierarchy a forest within an account: a parent of another account, the collection itself or one under it SHALL be refused as `PimdirError::Parent { collection, parent }` (code `collection-parent`), and a collection or parent the store does not hold as `PimdirError::Undeclared { collection }` (code `collection-undeclared`), the row left as it was. `PimdirStore::set_collection_presentation(collection, color, description, sort_order)` SHALL write the three together through `set_collection_presentation`, an undeclared collection refused as `Undeclared`. `PimdirCollection` SHALL carry them, `list_collections` ordering by `sort_order`.

#### Scenario: A folder moved under its own child
- **GIVEN** `Q1` under `Projects` under `INBOX`
- **WHEN** the owner places `INBOX` under `Q1`
- **THEN** it is refused as `Parent` and `INBOX` stays at the top (tests/collection_parent.rs)

### Requirement: The store holds coverage and rounds per source
`write` SHALL apply `OpenRound`, `SetRoundCursor`, `CloseRound` and `SetCoverage` with the canonical statements (`open_round`, `set_round_cursor`, `close_round`, `set_coverage`), the first in its batch after `ensure_collection`, `open_round` recording whether the round is a band round (`round_band`), which `load_round` answers as `PimdirRound::band`, and `Stamp` (`stamp_bindings`) after the batch's upserts, so a binding the batch inserted is stamped too (STORAGE §4.3, SYNC §5). The items a batch inserts SHALL draw their public ids in the order the batch upserts them, a page's members numbered in the order it names them. The level is closed to 1 and 2 (STORAGE §13), which the schema holds; the owner's read special-cases no other value.

### Requirement: A collection is listed with its coverage
`PimdirCollection::coverage` SHALL be the narrowest coverage of the collection's sources (the latest floor, the earliest ceiling, the oldest closing), `None` while one of them never closed a round (STORAGE §14.1); `list_coverage(collection)` SHALL answer it per source, with the scope and start of the round each has under way. A coverage moving restamps its collection (`sources_stamp_coverage`).

### Requirement: The owner evicts below a date
`PimdirStore::evict_before(collection, before)` SHALL run `evict_before` and `recompute_refcounts` in one transaction and answer the public ids evicted (`PimdirEvictReport`, STORAGE §11.3; `collect_before` and `PimdirCollectReport` before storage-draft-10, no alias kept): every live mail item older than `before` that owes nothing, an item conflicted, pending, or holding unpushed flags staying, an undated one too, and one whose seq holds a property, which no relisting restores (STORAGE §4.3). It is no delete: no tombstone, no push, the remote keeps every member a later widening names again. It SHALL refuse to run while a verb of the process is between two chunks (`PimdirError::InFlight`), read under the process's writer lock held exclusively ("A store never collects itself").

### Requirement: The owner releases bodies below a date
`PimdirStore::release_before(collections, before)` SHALL run `release_bases_before`, `release_before` and `recompute_refcounts` in one transaction and answer the public ids released (`PimdirReleaseReport`, STORAGE §11.4): every live mail item of the set whose `sort_key` is below `before` (`None` for no ceiling), the undated included, back to `Meta` with its summary, flags and bindings kept, a base or a shared body naming the body released with it (STORAGE §5, storage-draft-19: a message never diverges, so no merge reads it as an ancestor; tests/invariants_retention.rs `l1232_a_release_clears_only_the_released_shared_object`, `l1237_released_bodies_fall_to_the_collector_alone`). An item needing its body keeps it: conflicted, holding a conflicted binding, a pending create or a local edit, with no binding, or not bound by a source of its collection. It is no delete and no claim: a later round fetches and pushes nothing for it. It SHALL refuse to run while a verb of the process is between two chunks (`PimdirError::InFlight`), read under the process's writer lock held exclusively.

### Requirement: The mail reads count, page and search across collections
The reader SHALL answer, over a set of collections and under `PimdirMailFilter` (the read and attachment chips, `None` for either), `count_mail`, `count_mail_by_day` (per day of the `Date`, its `shift` the reader's offset from UTC in whole minutes, east positive), `count_unread` (per collection), `list_mail_page_filtered` and `search_mail` (newest first on `PimdirMailCursor`, `(sort_key, seq, collection)`, with summaries and addresses), from the committed rows (STORAGE §14.1). All but `search_mail` SHALL take a `since` floor on the sort key, undated mail below it and `None` setting none. `sum_mail` SHALL answer, under the same set and chips over `[since, until)` (either `None` for open), a `PimdirMailSum`: the messages, the summed size of those knowing it, and the count of those that do not. `like_pattern` SHALL build `search_mail`'s pattern from the words searched, `%` around them and `%`, `_` and `\` escaped. A page over several collections SHALL merge each collection's order, a seek on `items_by_sort` per collection below the cursor and one sort of their union cut to the page, on a store without statistics (STORAGE §9.3), `items_by_sort_global` being gone.

### Requirement: Items refer to each other
`PimdirStore::add_reference(from, to, role, origin)` SHALL run `add_reference` and answer the reference when recorded, or when a `User` one took over an `Auto` one, `None` when it changed nothing: a duplicate, or an end the store holds no row of under its kind (STORAGE §14.2). A role outside the vocabulary and a self-reference SHALL be refused by the schema. `remove_reference` SHALL delete one whatever its origin. `PimdirReader::references_from` and `references_to` SHALL answer an end's references in the canonical order. A reference SHALL go with the last row of either end, by the canonical trigger.

#### Scenario: Recorded once, read from either end
- tests/references.rs `a_reference_is_recorded_once_and_read_from_either_end`.

#### Scenario: Gone with the last row
- tests/references.rs `a_reference_goes_with_the_last_row_of_an_end`.

### Requirement: An item keeps local state
An item's properties (STORAGE §4.3) SHALL be the rows of `item_property(seq, key, value)` the vendored migration creates, keyed by the public id, so a property holds in every collection and account filing the seq, through a retention, a restore and a rekey, and goes with the last row holding the seq, by the canonical triggers, which also refuse a key, a value or a 65th value under one key past its bound and stamp every row holding the seq on a change. `io_pimdir::property` SHALL hold the rules with no I/O: `is_key`, `is_writable_key` (`pimdir/label` or a key outside `pimdir/`), `is_value` (1 to 1,024 bytes of UTF-8 without NUL), `fold` (a label lowercased by the full Unicode mapping, then trimmed of White_Space, as Annex A.2 folds `fn`), `same` (folded under `LABEL`, byte for byte under any other key) and `change`, the one fold of a `set-property` over the values held: its removes first, each taking the value held that is the same, then its adds in order, each adding nothing when a value held or added before it is the same, answering the rows written (a value removed and added again in the same spelling in neither) or the overflow past 64 values. `PimdirReader::list_item_properties(seq)`, `list_property_values(key)`, `list_property_holders(key)` and `list_value_holders(key, value)` SHALL run the canonical reads (§14.1). `PimdirStore::add_property(seq, key, value)` and `remove_property(seq, key, value)` SHALL write on the owner's own account on a `set-property`'s terms, in a transaction of their own, answering whether a row moved, and refuse a key the store or a producer cannot write, a value past its bounds and a 65th value as `PimdirError::Property` (`property-invalid`), a seq no row holds being refused by the schema. The sync never reads a property (SYNC.md §3).

#### Scenario: A label compares folded
- tests/properties.rs `a_label_compares_folded_and_is_respelled_by_a_remove_and_an_add`.

#### Scenario: Kept by a retention and an eviction, gone with the last row
- tests/properties.rs `a_property_outlives_a_retention_and_an_eviction_and_goes_with_the_last_row`.

#### Scenario: The owner writes nothing past a bound
- tests/properties.rs `the_owner_writes_no_property_the_store_cannot_hold`.

### Requirement: The drain applies a set-property to the store alone
`PimdirAction::SetProperty { seq, key, add, remove }` SHALL read and write the v1 payload of payloads/set-property.v1.schema.json, `add` and `remove` empty for a member the payload leaves out, one of them stated; a value past 1,024 bytes of UTF-8 SHALL be malformed though the schema counts characters (STORAGE §15.3), and a key under `pimdir/` other than `pimdir/label` malformed by the schema, so a producer refuses it at the enqueue. The drain SHALL apply one as no source and before the capability backstop, needing no capability (§15.2, §15.6): parked when no live row of its row's collection holds the seq, or when `change` overflows; else its rows written by `remove_property` and `add_property` and a receipt naming the seq. It stages no mutation and derives no push (SYNC.md §2).

#### Scenario: Applied as no source, parked where the owner parks it
- tests/properties.rs `a_set_property_applies_as_no_source_and_names_its_item`, `a_seq_no_live_row_of_its_collection_holds_parks_and_so_does_a_65th_value`, `a_producer_refuses_a_key_pimdir_keeps`.

#### Scenario: The payload vectors
- tests/payloads.rs, the 27 `set-property` cases of vectors/payloads.json.

### Requirement: A reader overlays a pending set-property on its collection
`PimdirReader::item_properties(collection, seq)` SHALL answer `list_item_properties(seq)` with, when the reader overlays the queue, every `set-property` pending on `collection` for that seq folded in append order by `change` (STORAGE §15.4): nothing folded when no live row of `collection` holds the seq, and a row overflowing folded into nothing. A row pending on another collection holding the seq shows once applied. An item listing's fold is unchanged: a `set-property` changes no item row a listing shows.

#### Scenario: A pending relabel
- tests/properties.rs `the_overlay_folds_a_pending_set_property_on_its_own_collection_alone`.

### Requirement: Files, and attachments standing for a message's parts
A collection of kind `application/octet-stream` (`summary::file::KIND`) SHALL hold files, its rows summarised by `PimdirFileSummary` in a `summary` row of component `file` (Annex A.7), listed A to Z by `list_summaries` (STORAGE §14.3). `PimdirStore::put_file(collection, link_id, summary)` SHALL write a file holding no body at `Meta`, or restate its summary and sort key when held, drawing the `seq` its key already has elsewhere, and SHALL refuse a collection of another kind (`PimdirError::NotFiles`). `summary::file::part_key` SHALL key an attachment `part:<message>#<section>`. `PimdirReader::list_attachments(account, message)` SHALL answer a message's files through its `attachment` references in the order recorded, the stand-in's summary and any placement's body. A stand-in SHALL go once no reference names it, by the canonical trigger.

`PimdirStore::put_item(collection, body)` SHALL write a body into a collection no source syncs (STORAGE §14.3), of kind `text/vcard` or `text/calendar`: its key, summary and sort key derived as a synced write derives them (Annex A), the item at `Full`, its summary, its automatic references (§14.2) and its pins in one transaction, a held key taking the new body with its public id and flags kept, answering the link id and the `seq`. It SHALL refuse a collection a source syncs (`collection_sources` answering any) as `PimdirError::Synced` and any other kind, undeclared included, as `PimdirError::NotUnbound`, writing nothing, the first read before the body is staged and again inside the transaction. Its body SHALL be staged before `BEGIN IMMEDIATE` under the process's writer lock held shared through the commit, as `PimdirSourceStore::write` stages its batch ("A body is written before its transaction opens"). `client::TIME_COLLECTION` SHALL be the local time collection's id, `U+0001` and `time`; `PimdirStore::ensure_time_collection` SHALL declare it, kind `text/calendar` under no account and named `time`, idempotently, and answer it. `PimdirStore::delete_unbound` SHALL delete such an item with its summary and release its pins.

#### Scenario: A stand-in is a Meta file
- tests/files.rs `a_stand_in_is_a_meta_file_listed_by_name`.

#### Scenario: A message lists its attachments and takes them with it
- tests/files.rs `a_message_lists_its_attachments_and_takes_them_with_it`.

### Requirement: The writer records the automatic references
A write recording an item's summary SHALL run the canonical rule statements for it (STORAGE §14.2): `link_senders_of` for a mail, and `link_invitations_of` when it carries an invitation; `link_sources_to` for a mail; `link_mail_from` for a contact; `link_invitations_to` and `link_parents_to` for a calendar item, and for a task `link_parents_of` when it names a parent and `link_sources_of` when it names a `mid`. Each records origin `auto` from the item stating the reference to what it names, never twice and never over a person's reference, and never removes one: a link made at the write stays when its end later changes. `PimdirMailSummary::invitation` SHALL be derived with the body (Annex A.1) and kept over a write without it.

#### Scenario: Whichever end lands first
- tests/references.rs `the_writer_records_the_automatic_references`.

#### Scenario: Linked at the write, never recomputed
- tests/references.rs `a_rule_links_at_the_write_and_never_recomputes`: the sender at `Meta`, the invitation once the body states it, both kept when the contact drops the address.

#### Scenario: A task refers to its project and its mail
- tests/references.rs `a_task_refers_to_its_project_and_its_mail`: the project held before the task, the mail synced after it, roles `parent` and `source` (`PimdirReferenceRole::Parent`, `Source`).

### Requirement: The audit's answers and the linking reads
`PimdirReader::sum_mail` SHALL count a message once across the set and take a `held` chip. `summary::file::part_key` SHALL answer `None` for a message under a writer-derived key, and `add_reference` SHALL answer the reference standing, new or not, `None` only for an end missing or derived. `PimdirStore::delete_unbound` SHALL delete an item no source binds and release its pins; `delete_collection` SHALL skip the recompute when `collection_holds_objects` answers false. `get_mail_row`, `describe_endpoint`, `search_contacts`, `search_calendar`, `search_files` and `list_attachments_by_account` SHALL answer their canonical statements.

#### Scenario: The linking reads
- tests/linking.rs, tests/files.rs `an_account_lists_its_attachments_and_deletes_unbound_files`.

### Requirement: A body entering the store stands for its attachments
A write SHALL record, in its transaction, the stand-ins of every `message/rfc822` body it brings into the store (STORAGE §14.3): a body a live, stored item under a key naming an identity gains, which `lookup_objects` did not find under that key in the account before the write. Each part `summary::mail::attachments` answers SHALL get a file at `Meta` holding no body in the account's attachments collection, keyed `part:`, with its file summary, unless the collection holds it, and an `auto` `attachment` reference from the message. The collection SHALL be the account's file collection with the role `attachments`, else `<account>/\u0001attachments` (`\u0001attachments` with no account) declared with the file kind, the name `attachments` and the role, the id pimdir STORAGE §14.3 makes a MUST since storage-draft-18 (vector 70 pins the bare form, tests/attachments.rs the account's). A body filed again, stored again or held before SHALL walk nothing: no backfill, no recompute.

A `part:` key is built over the `Message-ID` alone, so it stands for one message of the account (STORAGE §14.3, storage-draft-11). A body entering under a key another row of the account holds another body under, a message it does not agree with on `subject`, `date` and `sender` (§9: the three `lookup_objects` answers beside each holder's body, `PimdirHeldObject::agrees`), SHALL record no stand-in and no `attachment` reference: the keys are that message's, whose rows are neither replaced nor joined. Its own row still takes its mark and its invitation from its body. Read by the letter, one disagreeing holder is enough, whatever the others state. The row the body enters is no other row: the body it held before the write, which the lookup still answers, is left out, so a row whose own body is replaced, a draft edited down to its subject, records its parts. The same message under another body records the parts the collection lacks, as before.

#### Scenario: Recorded once, as the body enters
- tests/attachments.rs; sync vector 70 in tests/vectors_sync.rs.

#### Scenario: Another message under the key
- sync vector 158 (tests/vectors_sync.rs, whose seed now records the references a case's store states, through the canonical `add_reference`); tests/attachments.rs `a_body_under_another_messages_key_stands_for_nothing`, both failing with the rule removed, and `the_same_message_and_a_row_replacing_its_body_record_their_parts`, which fails when the row's own earlier body is read as another row's

### Requirement: A body gaining a row states the columns only the body gives
A write SHALL state, on the mail row of every live, stored item gaining a body (pimdir STORAGE Annex A.1), the columns only the body gives, over whatever the writer read without it. A body entering the store (no row of its key in the account held it before the write, `lookup_objects`) SHALL be walked once (`summary::mail::attachments::PimdirAttachmentWalk`), its mark stated and its invitation stated when it gives one, the same walk answering its stand-ins; a writer-derived key's body is walked for these too and stands for nothing. A body the account already holds SHALL be linked: the row's size is the object's, and its mark and invitation those a row holding that body states (`held_mail_summary`). A body no such row states a mark of (rows written before marks were read off bodies) SHALL be walked from its blob for the mark and the invitation of the new row alone: no stand-in recorded (§14.3) and the held rows left as they are, the writer's mark kept when the blob store lacks the body.

#### Scenario: A streamed body
- tests/attachments.rs `a_body_read_without_it_states_what_its_parts_give`: the header block's guess (an attachment, no invitation) written with the body reads as the body gives (none, the `UID`).

#### Scenario: A copy of a held body
- tests/attachments.rs `a_copy_of_a_held_body_takes_the_columns_its_body_gave`: a placement written with a held hash and its listing's summary takes the held row's mark and invitation and the body's size, and records no stand-in.

#### Scenario: A copy of a body held with no mark
- tests/attachments.rs `a_copy_of_a_body_held_with_no_mark_takes_the_columns_a_walk_gives`: held rows stating neither column and no stand-in, as an older writer left them; a copy guessing the opposite mark takes the walk's mark and invitation, records no stand-in, and the held rows still state neither.

### Requirement: Collections refusing tasks

`capability::CALENDAR_COMPONENT_VTODO` SHALL name `calendar.component.vtodo` (STORAGE §15.6, Annex B), outside the base set and so in no declaration list, read only where a row states it. The gate SHALL refuse with `PimdirError::Unsupported` naming `calendar.component.vtodo` an `add` or `update` whose new resource is a VTODO, and a `move` or `copy` of one, into a collection where a source concerned states `calendar.component.vtodo` `none` there or source-wide; a source stating no row refuses nothing by it. The gate is the producer's advice and the owner's backstop alike: the drain parks what it refuses, naming the capability and the source. `PimdirReader::accepts_vtodo(collection)` SHALL answer whether no source syncing the collection states `none` there, for a client choosing where tasks go.

#### Scenario: an events-only calendar
- GIVEN source caldav declaring `calendar.component.vtodo` `none` on Events
- WHEN a producer enqueues an add of a VTODO into Events
- THEN it is refused naming `calendar.component.vtodo` and caldav, a VEVENT is queued, `accepts_vtodo("Events")` is false and true elsewhere, and the same add queued before the declaration parks at the drain naming the capability (tests/capabilities.rs `a_calendar_refusing_tasks_refuses_a_task_and_takes_an_event`, `the_owner_parks_a_task_into_a_calendar_refusing_tasks`)

### Requirement: Which message ids a mail replies to

`PimdirReader::replied(message_ids)` SHALL answer which of the given ids some live mail replies to (`list_replied`), mail under the `sent` or `drafts` role aside: each id trimmed and stripped of one pair of enclosing angle brackets, an empty one dropped, compared bare and exactly, answered once each in code point order; `collections.role` missing reads as `NULL`.

#### Scenario: a reply and the person's own
- GIVEN INBOX holding a mail replying to asked@example.org and Sent (role `sent`) one replying to mine@example.org
- WHEN a reader asks for `<asked@example.org>`, ` mine@example.org `, never@example.org, asked@example.org and an empty id
- THEN it answers asked@example.org alone (tests/replied.rs)

### Requirement: An owner open that creates nothing
`PimdirStore::open_current(dir)` SHALL open the existing store as its owner, taking the same lock as `open` (`PimdirError::Owned` at once when another process holds it), and SHALL create nothing. It SHALL refuse, writing nothing, as `PimdirError::NotCurrent` with `PimdirNotCurrent::Absent` when no pimdir.db is under `dir` and `PimdirNotCurrent::Version { found: 0 }` when the database holds no schema, and every store the open contract refuses as `open` refuses it.

#### Scenario: Absent, of another version, owned
- tests/open_current.rs `an_absent_store_is_refused_and_not_created`, `another_schema_version_is_refused_and_not_migrated` (`user_version` 0 foreign, 2 corrupt), `a_store_another_process_owns_is_refused_at_once`; tests/store_version.rs `an_empty_database_is_not_created_by_open_current`

### Requirement: An add superseding an item

`PimdirAction::Add` SHALL carry `supersedes: Option<PimdirSupersedes>`, `PimdirSupersedes { collection, seq }`, encoded as the payload's `supersedes: { "collection", "seq" }` (STORAGE §15.3) and decoded strictly (a malformed one parks). The drain SHALL stage the add, parking it for a live duplicate link id before anything else, then in the same transaction tombstone the superseded item as a `remove` would and record the pair (`supersede_item`); a superseded item absent applies the add alone, and one no source binds is retained. The gate SHALL run the add against its collection and a `remove` of the superseded item against the sources binding it, as producer and as the owner's backstop.

#### Scenario: a parked add leaves the source in place
- GIVEN task 1 live in Inbox and a queued add into Next carrying `supersedes: {Inbox, 1}`, Next holding a live item under the add's link id
- WHEN the owner drains
- THEN the row is parked, task 1 is still live in Inbox and no supersession is recorded (tests/engine/supersedes.rs)

### Requirement: A producer stages its own body
`PimdirProducer::stage_body(bytes)` SHALL hash a body under the store's algorithm and write it to the blob tree while the producer's staging lock is held, answering the `PimdirObject` `enqueue` takes; `PimdirProducer::blob_writer()` SHALL do the same for a streamed body. A collector running between the stage and the enqueue SHALL be refused (`PimdirError::Staging`), so the body reaches the row that pins it.

The producer SHALL hold the staging lock for its staging window alone (STORAGE §8), not its lifetime: taken at the first `stage_body`, `blob_writer` or one-step enqueue, released once a committed enqueue of this producer pinned every body it staged whole, and kept until the producer drops after a streamed one, whose hash the writer alone knows. An open producer that stages nothing, an always-open frontend, keeps no collector out. The lock is taken before the enqueue transaction opens, so waiting out a collector never holds the write lock it needs.

#### Scenario: An idle producer
- tests/staging.rs `an_idle_producer_keeps_no_collector_out` (failed before the change: the collector was refused beside an idle producer)

#### Scenario: A collector between a stage and its enqueue
- GIVEN a producer that staged a body and has not enqueued yet
- WHEN the owner runs the collector, then the producer enqueues an `add` naming the body
- THEN the collector is refused with `Staging`, and the drain applies the add over the body (tests/staging.rs `a_body_staged_before_its_enqueue_survives_a_collector`)

### Requirement: A create refuses a link id live or pending
`PimdirProducer::enqueue_add(collection, link_id, flags, object, supersedes)` SHALL enqueue an `add` naming `link_id`, answering the queue row id, and SHALL refuse it with `PimdirError::Duplicate`, nothing appended, when the collection holds a live item under that link id (`live_item_for_link`, the check the drain parks on) that no pending `remove` or `move` withdraws, or when a pending `add` in the collection names it. The check and the append SHALL be one transaction, so two producers cannot both pass it.

#### Scenario: A create racing the same key
- GIVEN a collection with a live item `mid:a` and a pending add `mid:b`
- WHEN a producer adds `mid:a`, then `mid:b`, then `mid:c`
- THEN the first two are `Duplicate` (`Live(seq)`, `Pending(row)`) and leave the queue as it was, the third answers its row id (tests/staging.rs `a_create_naming_a_live_or_pending_link_id_is_refused`)

### Requirement: The submit intent is typed
`intent::PimdirSubmit` SHALL build and read the `submit` intent payload as payloads/submit.v1.schema.json types it (pimdir STORAGE Annex B.2): `v: 1`, the performing `source`, the envelope `from` and `rcpts` (at least one, none blank), the optional `subject` and the optional `copy` collection. The message is the row's body, `queue.object_hash`, never a member of the payload: `to_action(message)` SHALL validate and answer the `PimdirAction::Unknown` carrying it, its `object_hash` the message; `from_payload` SHALL read a payload strictly, refusing an unknown version, a missing or undefined member or an empty `rcpts` with `PimdirActionError`. `PimdirCollectionCreate` and `PimdirInvitation` SHALL require their `source` the same way.

### Requirement: An error carries a stable code
`PimdirError::code()` SHALL answer a stable kebab-case code per failure, the contract a consumer maps to its own output rather than matching the message: `store-version` (a `Version`: a draft's store, a marker, a version or a floor this release does not open, or no `format_version`), `store-uncreated` (an `Uncreated` or an absent `NotCurrent`), `store-foreign`, `store-not-current`, `store-corrupt` (a `VersionMismatch` or a `Damaged`), `store-hash-algo`, `sync-version`, `store-busy`, `store-owned`, `store-staging`, `store-in-flight`, `sql`, `io`, `json`, `action-malformed`, `binding-rebind`, `placement-unnamed`, `source-empty`, `conflict-unread`, `scope-not-mail`, `scope-invalid`, `collection-not-files`, `collection-synced`, `collection-not-unbound`, `collection-role`, `collection-queued`, `item-duplicate`, `unsupported`, `no-performer`, `ambiguous-performer`, `cutoff-invalid`, `flag-invalid`, and with `search` `query-refused`, `tag-refused`, `index-fts5-missing`, `query-unanswerable`, `index-busy`, `index-missing`, `index-outdated`, `index-query-only`, `index-refresh-broken`. A code never changes meaning; a new failure gets a new code.

No message SHALL advise deleting the store: a resync restores neither the queue, unsent mail, retained items, references nor items kept on the device. `Version` and `SyncVersion` say to move the store aside and sync a new one, naming both versions; `NotCurrent` says the sync engine has to create the store; the CLI prints the same.

#### Scenario: A later store
- GIVEN a store marked `storage-v2` at version 2
- WHEN an owner opens it
- THEN the error's code is `store-version` and its message names `storage-v1`, `sql::FORMAT_VERSION` (tests/queue.rs `a_later_store_is_refused_by_an_owner_alone`); a damaged store is `store-corrupt` (tests/stale_store.rs)

### Requirement: The public API names no foreign error type
`PimdirError::Sql`, `Unanswerable` and `Json` SHALL wrap the opaque `PimdirSqlError` and `PimdirJsonError`, which display the cause and give it through `Error::source` without naming rusqlite or serde_json types, so a major of either is not one of this crate. The `From` conversions the crate's own `?` relies on are hidden from the documentation and are no contract.

### Requirement: The public API is what a consumer or a spec duty needs
An item SHALL be public only where a consumer (himalaya, cardamum, calendula, neverest, carillon, android), a test of a reader or store duty the spec states, a doc test or a public signature names it; anything else is crate-private, and exposing it again is a minor. No module SHALL re-export another's item: a type is named by the module that owns it (`client::run::PimdirRunError`, `search::plan::PimdirSearchCursor`). This crate's own statements are crate-private, their text given by name through `sql::all` and `sql::search::all`; the canonical statements stay public constants. The MSRV is Rust 1.89, the AVX-512 intrinsics of base64-codec and quoted-printable-codec, which `mail` pulls through mime-rs (`client` alone builds with 1.88), built in CI, and from the first commit after 1.0.0 is published `cargo semver-checks` compares every change with it.

### Requirement: The enums consumers match grow without a major
`PimdirError`, `PimdirSyncEvent`, `PimdirEnumerated`, `PimdirWaitReason` and `PimdirQueryErrorCode` SHALL be `#[non_exhaustive]`: a consumer matching one keeps a wildcard arm, and a variant the spec adds is a minor. No other item SHALL be: an enum consumers build and do not match (`PimdirPushOutcome`) stays exhaustive, a variant added to it being a major. Structs stay pub-fielded and exhaustive, built as literals.

### Requirement: A store this crate may not write is never written
A store the open contract refuses SHALL be refused by every profile before any byte of pimdir.db changes, the journal mode included, a database declaring tables at `user_version` 0 being foreign (`PimdirError::Foreign`, `store-foreign`) for every profile, never `store-uncreated` nor `store-not-current`.

#### Scenario: Every refusal, every profile
- tests/store_version.rs, every refusal compared byte for byte before and after the owner's two opens, a reader and a producer (`refused_by_every_profile`); tests/stale_store.rs the same for a damaged store

### Requirement: The store records the derivation revision
The store SHALL record in `store_meta.derivation` the Annex A revision its summaries, addresses and sort keys were derived under (STORAGE §6): `init_store_meta` writes this crate's, `schema::DERIVATION`, 3. `set_derivation` sets rather than raises: an owner at an earlier revision than the store's SHALL record its own in the transaction of its first summary, address or file summary write (`schema::record_derivation`, run by `write_summary` and `upsert_file_summary`), so the next owner at a later revision re-derives what it wrote. A store at an earlier revision than this crate's is re-derived when an owner opens it ("A store derived under an earlier revision is re-derived on open").

#### Scenario: A later store
- tests/rederivation.rs `an_owner_leaves_a_store_a_later_revision_wrote`: a store at 4 keeps its rows and its revision across the owner's open, and reads 3 once an unbound card is written (fails against the crate before revision 3, which recorded 2)

### Requirement: A stated identity beginning like a derived key is escaped
The key a body states (a `Message-ID`, a vCard or iCalendar `UID`) SHALL be filed under `esc:` and the hint when the hint begins with one of the reserved prefixes `alt:`, `hash:`, `dup:`, `part:`, `file:` or `esc:` (STORAGE §9, `PimdirLinkId::RESERVED`, `PimdirLinkId::from_hint`), so it never reads as a key the writer derived. A connector naming the identity to its server strips the one leading `esc:`.

#### Scenario: A card whose UID reads like a hash key
- the summaries vector case card-reserved-uid.vcf (tests/summaries.rs)

### Requirement: An edit names the body it replaced
`PimdirAction::Update` SHALL carry `if_match: Option<PimdirHash>`, encoded as the payload's optional `if_match` (STORAGE §15.3): the body the producer read and replaced. The drain SHALL park the row, naming both bodies, when the item holds another body, and apply a row stating none over whatever the item holds.

#### Scenario: Two producers edit one read
- tests/store_rules.rs `an_update_whose_read_body_was_replaced_parks`

### Requirement: A resolution names the conflicts it settles
`PimdirAction::Update` SHALL carry `resolves: Option<Vec<PimdirHash>>`, encoded as the payload's optional `resolves` and read strictly as a non-empty array of distinct object names (STORAGE §15.3): the diverging bodies a person's resolution was decided over, which a producer deciding a conflict states, the `conflict_object` of each conflict it showed (`list_item_conflicts`, `list_conflicts`), and no other update. The drain SHALL run it as the engine's `Edit` with `resolves` (mutate.md), parking the row with the refusal's message, which names the conflict, when it meets a conflict, the item's or that of the binding it runs through, that `resolves` does not name, or states `resolves` and meets none. A resolution SHALL run through a conflicted binding whose diverging body it names when the item has one, in source order, the producer not knowing which binding the drain picks; any other `update` runs as before. An `update` of an item no source binds takes `resolves` on the same terms, its item's conflict the only one it meets.

#### Scenario: A queued edit predating the conflict
- GIVEN an item conflicted under `manual` and an `update` queued over the body it keeps, stating no `resolves`, or naming another body
- WHEN the owner drains
- THEN each parks naming the diverging body, the conflict and both bodies kept; a resolution naming it applies and settles it, and one naming it once it is settled parks (tests/item_conflict_settle.rs `a_queued_update_settles_only_the_conflict_it_resolves`)

#### Scenario: A resolution of a binding's conflict through another source
- GIVEN the owner draining as a source in no conflict, another source's binding conflicted with its remote
- WHEN a resolution naming that binding's body drains
- THEN it runs through that binding, its base adopting the conflict's revision and body (tests/item_conflict_settle.rs `a_queued_resolution_runs_through_the_binding_it_names`)

#### Scenario: The payloads
- vectors/payloads.json, its two valid `resolves` cases and five malformed ones, through tests/payloads.rs

### Requirement: A write staged with its body stages nothing when refused
`PimdirProducer::enqueue_with_body(collection, body, |hash| action)` SHALL hash the body, build the action from its hash, run the gate of §15.6 on the bytes in hand and, for an `add`, the duplicate check of `enqueue_add` on its link id or on the key the drain would derive from the body, then write the body and append the row in one transaction, answering `PimdirEnqueued`. A refused write SHALL leave objects/ as it was. `stage_body` with `enqueue` or `enqueue_add` keep working, a refused write there leaving its body for the collector. An `add` stating a `hash:` key the body in hand, stripped, does not give SHALL be refused as `PimdirError::HashKeyMismatch` (`hash-key-mismatch`), nothing appended, and a drain SHALL park one whose stored body does not give it (pimdir STORAGE §15.3; tests/capabilities.rs `a_uidless_resource_is_keyed_over_the_bytes_it_is_queued_with`, `the_owner_parks_an_add_stating_another_bodys_hash_key`, both failing before: a key derived from the body before its `X-PIMDIR-` properties left was queued and staged).

Every enqueue SHALL answer `PimdirEnqueued { handle, partial, link_id }`, `link_id` the key an `add` was checked under, the one it states or the one the owner derives from its body in hand, so a producer states no key and reports the one the store will hold; `partial` the partial supports the gate passed the action with, read with the body in hand where there is one, so a frontend warns without running `check` a second time (tests/capabilities.rs `a_checked_enqueue_answers_the_partial_supports_it_passed_with`). `enqueue_with_body_checked` is removed, `enqueue_with_body` answering what it did.

#### Scenario: A duplicate and an unsupported create
- tests/staging.rs `a_create_refused_for_its_link_id_stages_nothing`, tests/capabilities.rs `a_refused_create_stages_nothing`

### Requirement: An action on an item no source binds is the store's to settle
The drain SHALL never skip an action on an existing item no source binds, which would leave the row pending for ever (STORAGE §15.2 reserves skipping for a kind, a payload version or an intent the owner does not run). A `remove` SHALL retain the item, a delete nobody pushes, `retained_by` left `NULL` since no source's removal retired it (STORAGE §13), and so SHALL an `add` superseding such an item, on a bound one's terms: one whose `if_match` names another body parks, one meeting the item's conflict parks unless its `resolves` names it, and a resolution settles the conflict as it retains the item, the diverging body released (`write::settle_unbound`). In a collection no source syncs, an item kept on the device (`put_item`, STORAGE §14.3), a `set-flags` SHALL set its flags, as the change it is when it states `base` and parking over an unknown set, and an `update` SHALL write its new body as `put_item` writes one, its flags kept and its summary derived again, on an `update`'s usual terms: one whose `if_match` names another body than the item's parks naming both (STORAGE §15.3), checked before the item is found unbound; a body deriving no summary, or another key than the item's, parks. A `move` or a `copy` of such an item, and anything on an unbound item of a synced collection, SHALL park naming the item. Each applied row leaves its receipt and releases its pin as any other.

#### Scenario: A device-only event edited, flagged, moved and removed
- tests/unbound_items.rs `a_queued_action_on_an_item_no_source_binds_applies_or_parks` (failed before the change: the drain reported both rows skipped; its `retained_by` assertion failed on 55d2702, naming the drain handle's source, finding G20 of tests/generated)

#### Scenario: A device-only event edited over a replaced body
- tests/unbound_items.rs `an_unbound_edit_over_a_replaced_body_parks` (passed before this change: the fence was already checked in `stage_action`)

### Requirement: The drain reports the bodies a policy kept aside
`PimdirDrainReport::overruled` SHALL list, as `PimdirDrainOverruled { id, collection, link_id }`, every body a collection's conflict policy did not adopt while an applied row was written (SYNC §9), kept as a retained item under `link_id`: nothing else reports a body set aside during a drain. `PimdirDrainReport` is therefore not `Copy`.

#### Scenario: A drained edit under prefer-incoming
- tests/queue.rs `a_body_a_policy_overrules_during_a_drain_is_reported` (failed before the change: the retained item was kept and nothing reported it)

### Requirement: The journal mode is chosen when the store is created
The owner open SHALL set `PRAGMA journal_mode = WAL` when it creates a store, as STORAGE §4.1 recommends for a local one, and no handle SHALL set the journal mode of an existing store: a store its operator switched to a rollback journal for a network filesystem (STORAGE §8) stays on it through every owner, producer and reader open. README states the switch.

#### Scenario: A store on a rollback journal
- tests/store_rules.rs `a_store_on_a_rollback_journal_stays_on_it` (failed before the change: the producer's open set WAL again)

### Requirement: A purge cutoff is written as the stamps are
`purge_retained_before(cutoff)` SHALL refuse a cutoff not written as the store's stamps are, `%Y-%m-%dT%H:%M:%fZ` (STORAGE §11.2, the comparison being textual), as `PimdirError::Cutoff` (`cutoff-invalid`), purging nothing: a word (`now`) or an instant without milliseconds would purge what was never asked.

#### Scenario: A word and an instant without milliseconds
- tests/retention.rs `a_purge_cutoff_not_written_as_the_stamps_are_is_refused` (failed before the change: `now` purged the trash)

### Requirement: pimdir.db holds the canonical schema alone
This crate SHALL keep no state of its own in pimdir.db: the search index's lives in index.db (SEARCH §2), the locks in their own files. A store holding a table, a column, an index or a trigger 0001_init.sql lacks, whoever added it, SHALL be refused as damaged ("The schema check covers the triggers"), never dropped (STORAGE §6).

#### Scenario: An extra index
- tests/stale_store.rs `an_extra_index_is_a_damage_too`

### Requirement: A producer proves it can write without writing
`PimdirProducer::probe` SHALL take the staging lock shared without waiting and release it, and take the database's write lock and roll it back, so an app's check proves the store writable by its producer, the staging lock included, before its first write, writing nothing into the store (objects/ untouched). A collector holding the staging lock SHALL be reported at once as `PimdirError::Busy` (`store-busy`), never waited out. A producer whose staging window is open already holds the lock and probes the database alone.

#### Scenario: A collector holds the staging lock
- GIVEN a store whose objects.lock another process holds exclusively
- WHEN a producer probes, THEN it answers `Busy` at once; once the lock is released it answers Ok, and objects/ holds no file (tests/staging.rs `a_probe_takes_the_staging_lock_and_writes_nothing`)

### Requirement: A store derived under an earlier revision is re-derived on open
An owner (`PimdirStore::open` and `open_current`) opening a store at revision 1 or 2 SHALL re-derive every held message and task before it answers (`PimdirStore::rederive`, STORAGE §6): a keyset page of `list_held_mail`, then of `list_held_tasks`, 256 keys at a time, each body read through `PimdirBlobs::get` (one absent or failing its name derives nothing, the failing one moved into quarantine/) and derived as the kind's writer derives it; each page written in one immediate transaction through `write::rederive_item`, which writes the summary, addresses and lists (`write_summary`), the sort key (`set_sort_key`), the automatic references (§14.2) and a stamp, each only when it moved; and `set_derivation` recording 3 in the transaction of the last page. An open interrupted before then owes the re-derivation again, and the next owner open runs it from the first page. Link ids are never re-derived (SYNC §6). Revisions 1 to 3 moved only mail and task columns (Annex A.4's capture and contacts, A.1's header reading) and, for events, a zoned sort key §13 exempts from byte identity, restated when the item is next derived, so no event is paged. storage-draft-08 deletes `backfill_task_capture`: the re-derivation writes through the ordinary upserts, no backfill statement needed.

#### Scenario: Revision 1 or 2
- tests/rederivation.rs `an_owner_re_derives_a_store_an_earlier_revision_wrote`: 300 messages and a task whose rows an earlier revision left (a stale subject, date, sender name, address name and sort key) read their revision 3 columns after the owner opens the store at revision 1, then at 2, every page past the first 256 keys included; a row that did not move keeps its stamp and one that did draws a new one; the message keyed `(relay) <m0@example.org>` keeps that key with its `message_id` column `m0@example.org`; the task's sort key resolves through the IANA database; the store records 3 (fails with the re-derivation's writes removed)

### Requirement: Flags are columns, read as a set
A placement's flags and a binding's base flags SHALL be held in two columns of their row (pimdir STORAGE §4.3, §13): the system flags as bits of `items.marks` and `bindings.base_marks` (`codec::MARKS`, `codec::marks_to_int`: `\Seen` 1, `\Answered` 2, `\Flagged` 4, `\Draft` 8, `\Deleted` 16, each by its exact bytes), and every other flag, `\seen` included, in `items.keywords` and `bindings.base_keywords`, sorted bytewise and joined by one space, `''` for none (`codec::keywords_to_text`, `write::keywords`), the set marked known by `items.flags_known` and `bindings.base_flags_known`, an unknown set holding no bit and no keyword (the schema's `CHECK`). The owner sorts the keywords before it writes them, so a set restated in another order is the same text, moves no column and SHALL draw no stamp. Every read answers the set as one text joined by spaces, the system flags first then the keywords, `''` known and empty, `NULL` unknown, so every read keeps its columns. A flag the store cannot hold, empty or holding a space, a control or a non-ASCII character, SHALL be refused as `PimdirError::Flag` (`flag-invalid`) by a producer's enqueue and by an owner's write before anything is written, and SHALL park a queued row another producer wrote, never trimmed (`codec::is_flag`, `PimdirFlags::invalid`).

#### Scenario: A set and a flag the store refuses
- tests/flag_rows.rs `a_set_reads_back_whole_and_a_restatement_stamps_nothing`, `a_keyword_set_reads_back_sorted_and_a_reordered_restatement_stamps_nothing` (seven flags written in every rotation, `keywords` and `base_keywords` both `$Junk $junk Zeta \seen alpha ~last`, no stamp drawn), `a_flag_the_store_cannot_hold_is_refused_at_the_write`, `a_flag_the_store_cannot_hold_is_refused_at_the_enqueue_and_parked_by_the_drain`
- tests/owing_load.rs `a_system_flag_is_a_bit_and_its_lowercase_a_row` (`\seen` and `$label` held as the keywords `$label \seen`)
- tests/invariants_flags.rs: an unknown set holds no bit and refuses a keyword, a set becoming unknown holds nothing, a rename carries the flags

### Requirement: A summary's lists are value rows
A summary's lists SHALL be rows of `summary_value(item, role, position, value, name)` under the item's `summary` row (STORAGE §4.3, Annex A.1, A.4, A.6): an address under its role (`from`, `to`, `cc`, `bcc`, `email`, `organizer`, `attendee`, `contact`) with its display name, a message's `In-Reply-To` ids under `in-reply-to` and a task's categories under `category`, neither with a name (the schema's `CHECK`), `position` the document order within the role. They are written by `replace_values` and `insert_value` and read over a whole collection by `load_values_by_collection`, over a page or a batch by `load_values_by_link`, and for one item by `load_values`, the public summary types keeping their `Vec` fields (`write::PimdirSummaryValue`). `summary_value_by_value` serves the person axis and the reply axis from one index.

### Requirement: A list parameter is bound through temp.param
Every statement taking a list SHALL read it from `temp.param(slot, position, value)` (STORAGE §4.4), which `create_param` makes on every connection the crate opens and `clear_param` and `bind_param` fill inside the statement's transaction. A read over a whole collection and the same read over the link ids of the `links` slot are two statements, the second named `_by_link` (`load_summaries_by_link`, `load_values_by_link`), `:scoped` being gone. The statements call no JSON function.

### Requirement: A queued action's target is a column a rename follows
`queue.target_collection` SHALL hold the target a move, a copy or a superseding add names (STORAGE §4.3, §15.3), written by `enqueue_action` from `PimdirAction::target_collection`, read by the queue loads in place of the payload's, which keeps the id it was enqueued with, and followed by `rename_queue_targets` on every queued row, pending or parked: a parked row retried after the rename lands where it was meant to, where one left on the old id parked again on a target with no declared kind.

#### Scenario: A parked move retried after a rename
- tests/invariants_queue.rs `a_parked_move_retried_after_a_rename_lands_in_the_renamed_target`: a move into Archive parked, Archive renamed, the row retried and drained: applied into the renamed collection. Failed before, the drain parking it again (applied 0, parked 1)

A `submit`'s `copy` is the one collection a payload names that no column holds, and its performer files the copy where the payload says once the message is sent (STORAGE §14, §15.5). `rename_collection` SHALL rewrite it in the same transaction on every queued `submit` naming the old id, pending or parked: `list_queued_submits` reads them, `PimdirSubmit::from_payload` decodes each, no statement calling a JSON function, and `set_queued_payload` writes `PimdirSubmit::to_payload` back. A payload that does not decode is left for its performer to park.

#### Scenario: A send pending across a rename an earlier run made
- tests/receipts.rs `a_submit_queued_before_a_rename_files_its_copy_in_the_renamed_collection`: two submits filing into Sent, one parked, and one filing into Drafts; Sent renamed; the pending one is replaced by its copy's add on the new id, the parked one names it too, the Drafts one is left alone. Failed before with "FOREIGN KEY constraint failed" (neverest N4)

#### Scenario: A rename behind a pending move
- tests/invariants_queue.rs `l558_l1722_a_rename_follows_into_pending_targets`: a rename follows into a pending move's target and into a superseding add's, a plain add left alone

### Requirement: A writer writes the shapes the schema holds
The schema holds the shapes of STORAGE §13 by `CHECK`, so a row in another shape is refused by SQLite (`sql`, a constraint failure) rather than stored. The crate SHALL write none, and SHALL refuse by name what a caller can state in another shape where it knows the rule:

- **A base has one witness.** `insert_binding` and `update_binding` bind `base_present` from the binding's base and the three value columns from it alone, so none states a base without it; `binding_from_row` reads `base_present` alone, no value column standing in for it.
- **A scope bound is an instant at seconds precision.** `PimdirScope::malformed_bound` names the first bound not written `YYYY-MM-DDTHH:MM:SSZ`; `prepare_sync` and `sync` refuse it before a remote is asked, and `write` refuses it in `OpenRound`, `CloseRound` and `SetCoverage` before their statement runs, as `PimdirError::ScopeBound` (`scope-invalid`).
- **A size is never negative.** A mail or file summary stating a size no `INTEGER` holds (above `i64::MAX`) is written with an unknown size (`write::stated_size`), never the negative figure its bits read as.
- **A message's date is an instant at seconds precision, or none.** A mail row's `summary.date` takes the shape Annex A.0 writes an instant in, `YYYY-MM-DDTHH:MM:SSZ`, or `NULL` (STORAGE §13, storage-draft-11). The derivation writes no other (`summary::mail::instant`, years 1900 to 9999). A summary a caller states with another text, an empty one, a fraction of a second, an offset, a lowercase designator or a date alone, is stored with no date (`PimdirSummary::stored`, `summary::mail::usable_date`), as an unparseable `Date` is, never refused: one member a connector dated otherwise would fail its whole page for ever. The same reading holds wherever a date is compared: a scope reads such a message in every scope (`PimdirScope::contains`, SYNC §5), and the agreement of §9 reads it as absent (`PimdirHeldObject::agrees`, `seq_for_link_any`).
- **Stamps are SQLite's.** Every `created_at`, `applied_at`, `retained_at`, `covered_at` and `round_started_at` is written by a canonical statement; the crate binds none.

What a caller alone states and no rule of the crate shapes (an empty source, account, collection id, handle or link id; a receipt `seq` below 1 through `acknowledge_action`) is left to the schema's refusal, the store unmoved.

#### Scenario: A scope bound of another shape
- GIVEN a mail collection and a scope whose bound is a date alone, carries milliseconds, an offset or a space, or is empty
- WHEN a sync runs under it, or a write opens a round, closes one or restates a coverage with it
- THEN each is refused as `scope-invalid` naming the bound, no listing asked and no round opened (tests/scoped_sync.rs `a_scope_bound_of_another_shape_is_refused_before_any_write`)

#### Scenario: A size above every integer
- tests/store_rules.rs `a_stated_size_no_integer_holds_is_unknown`: `u64::MAX` lands with no size, `i64::MAX` with its own; the write fails on a `CHECK` with the wrapping cast

#### Scenario: A date of another shape
- tests/store_rules.rs `a_stated_date_of_another_shape_is_no_date`: a fraction, an offset, a lowercase designator, a date alone, an RFC 5322 text and an empty one each land with no date, an instant with its own, and the same member in another mailbox shares its public id; the write fails on the `CHECK` with only the empty text read as none. src/collection.rs `a_scope_holds_its_floor_not_its_ceiling_and_every_undated_message`

### Requirement: A queued remove and a queued flag change say what their producer read
The drain SHALL stage a `remove` as `PimdirMutation::Remove` carrying its `if_match` and its `resolves`, and a `set-flags` as `PimdirMutation::SetFlags` carrying its `base` ([mutate](mutate.md); STORAGE §15.2, §15.3). A `remove` whose `if_match` names another body than the item holds SHALL park naming both, checked before any binding is read; one meeting a conflict, the item's or that of the binding it runs through, SHALL park naming it unless its `resolves` names each, and one stating `resolves` and meeting none SHALL park; a resolution runs through a conflicted binding whose diverging body it names, as an `update`'s does. A `set-flags` stating `base` SHALL park over an item whose flag set is unknown. A producer refuses a `base` holding a flag the store cannot hold (`flag-invalid`) and an unknown set as a base (`action-malformed`). The capability gate reads a `set-flags` stating `base` against the current set, never against its base (Annex B.1).

The overlay SHALL fold each as the owner would apply it (STORAGE §15.4): a `set-flags` stating `base` as the change it is over the set the item shows, and nothing over an unknown set; a `remove` whose `if_match` names another body than the item shows, or meeting a conflict its `resolves` does not name, takes nothing out. The search tag plan (`PimdirSearchTagPlan::stage`) states the set it read as `base`, folding the pending flag changes the same way.

#### Scenario: The drain and the overlay agree
- tests/queue.rs `a_queued_flag_change_stating_its_base_keeps_a_flag_landed_since`, `a_queued_flag_change_stating_its_base_parks_over_an_unknown_set`, `a_queued_remove_stating_its_body_parks_over_another`, `a_queued_remove_resolving_no_conflict_parks`; tests/item_conflict_settle.rs `a_queued_remove_settles_only_the_conflict_it_resolves`

### Requirement: A queued move meeting a conflict parks
The drain SHALL park a `move` meeting a conflict, the item's or that of the binding it runs through, naming the diverging body, whatever it states (STORAGE §15.2, §15.3, storage-draft-11): it is staged as `PimdirMutation::Move`, which is refused over one ([mutate](mutate.md)), and nothing is written in either collection. A `copy` meets none. The conflict is settled first, by an `update` or a `remove` stating `resolves`, and a `move` queued behind that resolution applies in the same drain.

The overlay SHALL fold nothing for such a `move` (§15.4), in the collection it leaves, where the item stays listed and counted, and in the one it names, where it does not arrive (`get_item`, `count_items` and every page). A reader does not know which binding the owner runs the row through, so it reads a move as it reads an ordinary `update`: applied only over no conflict at all, the item's or any binding's, the overlay never showing what the drain parks. An item standing in a conflict arrives in the target only when the pending rows of the collection it leaves, folded in order, settle it before the move.

#### Scenario: Refused, parked, folded into nothing, then settled and moved
- tests/item_conflict_settle.rs `a_move_over_a_conflicted_item_is_refused_and_parks`: it fails with the refusal removed, with the move folded out of its collection ("not folded"), with the arrival shown ("nor in"), and with the resolution queued before the move left unread ("folded: brought in")

### Requirement: An enqueue answers a handle
Every enqueue of `PimdirProducer` SHALL answer a `PimdirActionHandle`, as `PimdirEnqueued::handle` (which converts into one): the row's `id` under the identity of the store that drew it (`PimdirStoreIdentity`, its `store_id` and `incarnation`, read in the enqueue's transaction; STORAGE §4.5, §15.4). A handle prints as the three joined by periods and parses back (`Display`, `FromStr`); a bare id, an `i64` or its decimal string, is a handle stating no store. `PimdirProducer::action_status`, `PimdirReader::action_status`, `PimdirStore::drop_action` and `PimdirStore::cancel_action` SHALL take either: a handle answered under another store id or incarnation than the store's reads `PimdirActionStatus::Reset`, nothing read of the row, and is refused by a cancel as `PimdirError::Reset` (code `store-reset`), nothing removed, a restored copy handing the id to another row; a bare id is followed unchecked. `acknowledge_action`, `replace_action` and `fail_action`, an owner's on rows it just read, take the bare id.

#### Scenario: A restore between the enqueue and the status
- tests/queue.rs `a_handle_follows_its_row_until_the_stores_identity_moves`

### Requirement: A parked row is retried on request alone
`PimdirStore::retry_action(action)` SHALL put a parked row back among the pending ones through the canonical `retry_action` (STORAGE §15.5): its error cleared, its id and its attempts kept, so the next drain meets it in its place in the append order. It SHALL answer `true` for a row it put back and `false` for one pending or gone, and SHALL name the row as `drop_action` does, a handle of another store or incarnation refused as `PimdirError::Reset`, a bare id taken unchecked. Nothing in the crate calls it of its own accord: a drain lists no parked row. Any parked row is put back, not an unconfirmed one alone; one parked for a failure of the store parks again.

#### Scenario: Retried, then parked again
- tests/queue_text.rs `a_parked_row_is_retried_on_request_keeping_its_id_and_attempts`

### Requirement: An intent whose outcome is unknown is parked unconfirmed
`PimdirStore::unconfirm_action(id, detail)` SHALL park the row through the canonical `unconfirm_action(id, detail)` (STORAGE §13, §15.2, storage-draft-11), which alone writes the reserved prefix `unconfirmed: ` (`codec::UNCONFIRMED`) before `detail`, counts the attempt and answers the id of the row it parked. The crate hands it `detail` scrubbed as a failure's text is and writes no prefix of its own. It answers whether a row had the id. The statement writes nothing over an action the owner applies itself (`add`, `set-flags`, `remove`, `move`, `copy`, `update`, `set-performer`) and answers nothing for it, as for a row that is gone: the crate tells the two apart by reading the row, and refuses the first as `PimdirError::NotIntent` (`action-not-intent`), its apply being a transaction of the store, which commits or does not.

The state SHALL be read from the prefix: `PimdirActionStatus::Unconfirmed { collection, kind, attempts, detail }` from `action_status`, `detail` the text after the prefix, and `PimdirParkedAction::unconfirmed()` on a parked listing (`codec::unconfirmed`). No drain retries the row. It leaves the state in three ways only (§15.5): `acknowledge_action`, with its receipt; `retry_action`; `drop_action`.

No caller's free text SHALL write the prefix nor lose it by accident. `fail_action(id, Some(text))`, and every park of the drain, hands its text, scrubbed, to the canonical `park_action`, which records one beginning with the prefix behind `failed: `, whole, so the row reads `Parked`: a failure is never an unknown outcome, and a server's error relayed as it came cannot forge one. The crate adds no `failed: ` of its own: the statement holds the rule (§15.2), for an owner of any implementation. A performer meaning the state calls `unconfirm_action`, whose `detail` is kept whole after the prefix, one beginning with the prefix's own words included.

#### Scenario: Three ways out, and a text that forges nothing
- tests/queue_text.rs `an_unconfirmed_intent_is_retried_by_no_drain_and_leaves_three_ways`, `a_failure_text_never_forges_the_reserved_prefix`

### Requirement: Several actions are enqueued in one transaction
`PimdirProducer::enqueue_batch(&[PimdirEnqueue])` SHALL append every action of the batch in one transaction, in the order given, or none (STORAGE §15.1), each `PimdirEnqueue` a collection, an action and, where it carries a body, the object `stage_body` answered (`staged`) or the bytes in hand (`body`). Each action SHALL be typed, gated once (§15.6) and, an `add`, checked for its key as `enqueue_add` checks it, over the store as the actions before it in the batch leave its queue, so a performer one of them chose and a key one of them takes are seen. The staging lock SHALL be held across them all until the commit. A body in hand SHALL reach the blob tree only once the last action passed, before the commit, so a batch refused stages nothing; one that a later action of the batch names by hash is read from the batch. Bytes hashing to another name than the action's object refuse the batch. The batch answers a `PimdirEnqueued` per action, in order: the row's handle and the partial supports its gate computed.

`enqueue`, `enqueue_add`, `enqueue_with_body`, `enqueue_user_body` and the three `enqueue_collection_*` are a batch of one and answer `PimdirEnqueued` (the audit's line C6): no caller runs `check` then enqueues. `PimdirSearchTagPlan::stage` enqueues its `set-flags` as one batch, where it gated each then enqueued each.

#### Scenario: All or none
- tests/queue_text.rs `a_batch_is_appended_whole_in_order_or_not_at_all`

### Requirement: A drain applies a bounded run in one transaction
`PimdirSourceStore::drain` SHALL apply the pending rows in ascending id in runs of at most `PimdirSourceStore::RUN` (64), each run one `BEGIN IMMEDIATE` transaction and each action a savepoint of its own in it (STORAGE §15.2): the savepoint opens, `claim_action` runs first, the action is applied, its receipt recorded, the savepoint released. A failed apply, an outcome that parks, a claim lost or an error, SHALL be rolled back to its savepoint before anything else, the savepoint then released, and its park or its retry recorded after that, in the run's transaction outside the savepoint; the run goes on with the next row. A row the drain parks without applying (a malformed payload, an intent no source performs) is parked in the run's transaction, and an unknown payload is left untouched. A run that does not commit applies none of its actions; its failure is the drain's, the runs before it standing, and the report counts a run only once it committed. A body an apply found failing its name is moved into quarantine/ after the run's commit, the move needing the writer lock the run holds shared.

#### Scenario: A failure in the middle
- GIVEN 135 rows, every third a `set-flags` of an unknown seq and every third an `update` whose body is gone
- WHEN the owner drains
- THEN 45 apply with their receipts, 45 park with one attempt, 45 stay pending with one attempt, in three runs (tests/queue_text.rs `a_failing_action_in_a_run_parks_alone_and_its_neighbours_apply`)

#### Scenario: An action that wrote before it failed
- tests/item_conflict_settle.rs `an_action_parking_after_it_wrote_is_undone_alone_in_its_run` (fails with the rollback to the savepoint removed, as `an_add_superseding_a_conflicted_item_parks_whole` does)

### Requirement: local/ is the owner's own
`PimdirStore::local_dir()` SHALL create the store's local/ when absent, `0700`, and answer its path (STORAGE §3, §18). The crate defines nothing it holds and keeps nothing of its own beside the store but a restore's staged database, there for the length of the restore. `PimdirStore::open` and `open_current` SHALL refuse, as `PimdirError::Exposed` naming it, a local/ that is a link or a file, or a directory another user can read or write; a reader and a producer ignore it. The collector never walks it, and a backup copies it.

#### Scenario: Created on demand, never walked
- tests/store_text.rs `the_local_directory_is_the_owners_alone`

### Requirement: A lock file is never replaced, and its holder checks
The crate SHALL never remove, rename nor replace owner.lock, objects.lock nor index.lock (STORAGE §8), a restore included. Before every write transaction of an owner (`client::begin`, which every `BEGIN IMMEDIATE` of `PimdirStore` and `PimdirSourceStore` goes through, the autocommit writes, and `write` before its bodies land), `PimdirLock::verify` SHALL check that the file held locked is still the one at its path: on Unix `fstat` on the held description and `lstat` on the path answering one device and one inode. Otherwise the write SHALL fail as `PimdirError::LockReplaced` (`lock-replaced`) naming the path, nothing written, and every later check of the handles sharing the lock SHALL fail the same way, the file put back or not: the owner gave the store up. A producer SHALL check the staging lock it holds the same way before its enqueue transaction, a collector locking a new file at the path not seeing its window. Elsewhere than Unix the check passes, a locked file not being replaceable under its holder.

#### Scenario: Replaced under a live owner, and under a producer's window
- tests/store_text.rs `an_owner_whose_lock_file_was_replaced_writes_nothing_more`, `a_producer_whose_staging_lock_was_replaced_enqueues_nothing`

### Requirement: A producer holds the staging lock across every body it names
The enqueue transaction SHALL hold the staging lock shared across any `store_object` or `pin_object`, whether or not the producer wrote the blob, and across the verification of a body it names without writing, until the transaction commits (STORAGE §8): a body named by the action, or one an object row is written for, that this producer did not stage inside the window it still holds takes the lock, is verified under it, and its shard directory is flushed before the row commits, the entry perhaps another writer's, moved and not flushed yet (§5).

### Requirement: A store is backed up consistently and restored under a new incarnation
`PimdirReader::backup(target)` SHALL copy the store into `target` (STORAGE §8), a directory absent or empty (`PimdirError::Occupied`, `backup-occupied`, otherwise): holding the staging lock shared from before the database is read until the last file is copied, pimdir.db through `VACUUM INTO`, then every body of objects/ under its shard, every regular file of quarantine/ and local/ whole. Directories SHALL be `0700`, files `0600`, each file flushed and each directory after its files. A writer's temporary, a link and any entry that is not the store's are left out, the last two named in `PimdirCopyReport::skipped`. The lock files and index.db are not copied. The copy's database is one file in a rollback journal mode.

`PimdirStore::restore(dir, backup)` SHALL put a backup back as the store at `dir`: refused before anything is touched when the backup's database is one this crate does not open as an owner; held under the owner lock (`Owned` when another process holds it or a handle of this process is open), the staging lock taken exclusively (`Staging`) and the process's writer lock. It SHALL read the replaced store's incarnation and journal mode when that store can still be read, copy the backup's bodies and quarantined files in, a file the store holds already under its name kept (`kept`), stage the database under the local/ it found, raise its incarnation there (`raise_incarnation`, given the replaced one) before it takes its name, then remove the old pimdir.db with its `-wal`, `-shm` and `-journal`, replace what local/ holds by the backup's, the staged database aside, and rename the staged one onto pimdir.db, flushing the directory. A backup holding a file under the staged name in its local/ SHALL be refused before anything is touched. Stopped before the old database is removed, a restore SHALL leave the store it found, its database and its local/ as they stood beside bodies put in; stopped after, a directory holding no pimdir.db. The restored database takes the journal mode of the store replaced, WAL when there was none. index.db stays, its indexer rebuilding it for another incarnation. A restore interrupted between that removal and the rename leaves no pimdir.db, which no program opens as a store, and is run again.

Storage-draft-11 states the restore as the crate runs it (STORAGE §8): bodies merged, a name held keeping its file and no body unlinked, the bodies the replaced store alone named left as orphans for the collector; local/ replaced whole; the database last, its incarnation raised before it takes its name; the journal mode of the store replaced; the lock files and index.db left; a backup copying no temporary, no lock file and no index. Read against src/client/backup.rs, one order moved: local/ was replaced before the bodies were merged, so a restore stopped at the bodies left the replaced database beside the copy's local/. It is now replaced after the old database is removed, and §8 says what each window leaves.

#### Scenario: A restore stopped while it merges the bodies
- GIVEN a store and a backup of another, whose one body cannot be put in
- WHEN the restore fails there
- THEN the store opens as it stood, its incarnation and its local/ unchanged, and the restore run again goes through (tests/store_text.rs `a_restore_stopped_at_the_bodies_leaves_the_store_it_found`)

#### Scenario: A backup under a running producer, and two restores
- tests/store_text.rs `a_backup_taken_under_a_running_producer_is_consistent`, `a_restore_answers_a_new_incarnation`

#### Scenario: Bodies merged, the index and the journal mode kept
- tests/store_text.rs `a_restore_merges_bodies_and_keeps_the_index_and_the_journal_mode`: refused (`Staging`) while a producer stages a body, nothing touched; the body both hold keeps its file, by its inode; the body the replaced store alone named stays until the collector removes it; index.db byte for byte; a store in a rollback journal mode restored in it, and WAL where the restore replaces none

### Requirement: The deep check hashes every body
`PimdirReader::check_deep()` SHALL answer a `PimdirDeepReport` (STORAGE §7): what `PRAGMA integrity_check` answers beside `ok`, the rows of `PRAGMA foreign_key_check`, and, every object row's body hashed against its name, streamed, the rows whose body is `missing` or `failing`. It SHALL report and move nothing: a body failing its name stays where it is, an owner's read being what moves it into quarantine/.

#### Scenario: A flipped byte
- tests/store_text.rs `a_flipped_byte_is_reported_by_the_deep_check`

### Requirement: An eviction keeps a delivered create
`evict_before` runs the canonical statement, which since draft 10's third batch keeps an item a delivered create binds (STORAGE §11.3): what was staged on it is owed to the page that lands it (tests/store_text.rs `an_eviction_keeps_a_delivered_create`; not seen to fail on the statement before, which the vendored copy no longer holds).

### Requirement: A write ensures a collection once and reads a handle's link once
`write::apply` SHALL run `ensure_collection` once per collection of a batch, and SHALL read the link an upserted handle is bound to once, before any binding of the batch is written, handing it to the read of the hub the batch touches (`batch_links`) rather than looking it up again (the audit's line P4). A load resolves its handles one statement each: no canonical statement reads the links of a slot of handles, and the crate adds no statement text of its own for it.

### Requirement: A copy never leaves part of a file under a name
`store backup` and `store restore` SHALL write every file as a body is written (STORAGE §5): the source opened before anything is created, its bytes into a period-prefixed temporary beside the final name, flushed, then moved onto the name without replacing it (`link(2)` then `unlink(2)`). A body the target holds already under its name SHALL be verified: a sound one is kept, one failing its name is moved into quarantine/ (the restore holding the owner lock and the staging lock exclusively) and the copy put in its place. A body of the source failing its name SHALL be put in nowhere and named in the report's `skipped`. A backup SHALL copy its database under a temporary name and give it pimdir.db last, so a backup stopped part way holds no pimdir.db, which no restore takes.

#### Scenario: Unreadable, truncated and stopped
- GIVEN a store's body made unreadable during a backup, then a backup body made unreadable during a restore, then the store's body truncated under its name
- WHEN each copy runs and is run again
- THEN the stopped backup holds no pimdir.db, the stopped restore leaves nothing under the body's name, and the rerun puts the backup's body in, the truncated one in quarantine/ and `check --deep` sound (tests/store_text.rs `a_backup_and_a_restore_never_leave_part_of_a_file`)

### Requirement: A reader answers from one snapshot
A reader answer spanning several statements (`list_items_page_*` and every listing through the overlay, `count_items`) SHALL read them in one read transaction (STORAGE §8), so a sync committing between two of them is seen whole or not at all, rolled back when the answer is read; a connection in a transaction already, an owner reading through its own, reads in that one.
