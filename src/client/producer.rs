//! # The queue
//!
//! The producer role (STORAGE §8, §15.1), whose only write is the
//! enqueue transaction, one action or a batch of them, and the owner's
//! drain (§15.2), which stages each action through the mutate verb and
//! deletes its row under one savepoint, a bounded run of them in one
//! transaction.

use core::{pin::pin, slice};

use alloc::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use std::{
    cell::RefCell,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use io_free::{
    buffer::ReadBufferNone,
    io::Io,
    pump::{Pump, PumpState},
};
use log::debug;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, named_params};

use crate::{
    capability::{
        COLLECTION_CREATE, COLLECTION_DELETE, COLLECTION_RENAME, PimdirPartial,
        PimdirSourceCapabilities,
    },
    change::PimdirWriteOp,
    client::{
        PimdirDuplicate, PimdirError, PimdirSourceStore, PreparedCached, begin, bind_list,
        blobs::{self, PimdirBlobCheck, PimdirBlobStage, PimdirBlobWriter, PimdirBlobs},
        busy_or_sql, capability,
        lock::PimdirLock,
        modes, prepare_connection, property,
        reader::{PimdirItem, item_from_row},
        record_failure, record_receipt, rows, schema,
        write::{self, Staging},
    },
    codec::{
        self, PimdirAction, PimdirActionError, PimdirActionHandle, PimdirPayloadOutcome,
        PimdirStoreIdentity, PimdirSupersedes,
    },
    collection::PimdirCollectionId,
    coroutine::{PimdirCollectionLoadParams, PimdirStoreOutput, PimdirStoreSeam, PimdirStoreYield},
    hash::PimdirHasher,
    hub::{PimdirHub, PimdirSourceId},
    intent::{PimdirCollectionCreate, PimdirCollectionDelete, PimdirCollectionRename},
    load::{PimdirLoadSelection, PimdirLoaded},
    mutate::{self, PimdirMutateParams, PimdirMutation, pimdir_mutate},
    object::{PimdirHash, PimdirObject},
    placement::{
        PimdirFlags, PimdirHandle, PimdirLevel, PimdirLinkId, PimdirPlacement, PimdirSortKey,
        PimdirStatus,
    },
    sql, summary,
    version::PimdirProfile,
};

/// A pimdir store opened as a producer (STORAGE §8, §15.1).
///
/// A process that originates mutations without owning the store, whose
/// sole write is the enqueue. It holds the staging lock shared for its
/// staging window alone (§8): from the first body it stages until a row
/// pins every body it staged, so a body is never swept before its row,
/// and an idle producer, an always-open frontend, keeps no collector out.
///
/// ```no_run
/// use io_pimdir::{
///     client::{PimdirError, producer::PimdirProducer},
///     placement::{PimdirFlags, PimdirLinkId},
/// };
///
/// # fn main() -> Result<(), PimdirError> {
/// let card = b"BEGIN:VCARD\r\nVERSION:4.0\r\nUID:a\r\nFN:A\r\nEND:VCARD\r\n";
///
/// let mut producer = PimdirProducer::open("store", "app")?.for_account("me");
/// let object = producer.stage_body(card)?;
/// let link_id = PimdirLinkId("a".into());
/// let flags = PimdirFlags::default();
/// let object = Some(&object);
///
/// match producer.enqueue_add("contacts", &link_id, flags, object, None) {
///     Ok(queued) => println!("queued as action {}", queued.handle),
///     Err(err) => println!("{}: {err}", err.code()),
/// }
/// # Ok(())
/// # }
/// ```
pub struct PimdirProducer {
    conn: Connection,
    blobs: PimdirBlobs,
    dir: PathBuf,
    /// The staging window: the lock while a staged body waits for its row.
    staging: RefCell<PimdirStaging>,
    producer: String,
    account: Option<String>,
}

/// A producer's staging window (§8).
#[derive(Default)]
struct PimdirStaging {
    /// The staging lock, held shared while the window is open.
    lock: Option<Arc<PimdirLock>>,
    /// The bodies staged whole that no enqueue of this producer pinned yet.
    unpinned: BTreeSet<PimdirHash>,
    /// Whether a streamed body was staged: its hash is the writer's to
    /// know, so the window stays open until the producer drops.
    streamed: bool,
}

impl PimdirProducer {
    /// Opens the store rooted at `dir` as producer `producer`, a
    /// diagnostic name recorded on each row. The store must exist at the
    /// current version: a producer never creates one, and a directory
    /// with no database is [`PimdirError::Uncreated`]. Every store the
    /// owner's open refuses is refused here too (STORAGE §6, §18), writing
    /// nothing.
    pub fn open(dir: impl AsRef<Path>, producer: impl Into<String>) -> Result<Self, PimdirError> {
        let dir = dir.as_ref();
        if !dir.join("pimdir.db").is_file() {
            return Err(PimdirError::Uncreated);
        }
        modes::check(dir)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(dir.join("pimdir.db"), flags)?;
        prepare_connection(&conn)?;
        // NOTE: the journal mode is the owner's, chosen when it created the
        // store (§8): a producer writes no database header.
        schema::check(&conn, PimdirProfile::Producer)?;

        Ok(Self {
            conn,
            blobs: PimdirBlobs::open(dir),
            dir: dir.to_path_buf(),
            staging: RefCell::default(),
            producer: producer.into(),
            account: None,
        })
    }

    /// The staging lock, taken shared when the window opens: a collector
    /// running is waited out, its work being bounded.
    fn hold(&self) -> Result<Arc<PimdirLock>, PimdirError> {
        let mut staging = self.staging.borrow_mut();
        if let Some(lock) = &staging.lock {
            return Ok(Arc::clone(lock));
        }
        let lock = Arc::new(PimdirLock::stage(&self.dir)?);
        staging.lock = Some(Arc::clone(&lock));
        Ok(lock)
    }

    /// Notes that a row pinned `hash`, closing the window once every body
    /// staged whole is pinned and none was streamed.
    fn pinned(&self, hash: Option<&PimdirHash>) {
        let mut staging = self.staging.borrow_mut();
        if let Some(hash) = hash {
            staging.unpinned.remove(hash);
        }
        if staging.unpinned.is_empty() && !staging.streamed {
            staging.lock = None;
        }
    }

    /// Whether this producer staged the body under `hash` inside the
    /// window it still holds: staged whole and not pinned yet, or perhaps
    /// streamed, a stream's hash being its writer's to know.
    fn staged(&self, hash: &PimdirHash) -> bool {
        let staging = self.staging.borrow();
        staging.lock.is_some() && (staging.streamed || staging.unpinned.contains(hash))
    }

    /// The write side of the blob directory, holding the staging lock.
    fn stage(&self) -> Result<PimdirBlobStage, PimdirError> {
        Ok(PimdirBlobStage::new(self.blobs.clone(), self.hold()?))
    }

    /// Proves the store writable by this producer without writing anything
    /// into it, for an app's `check`: takes the staging lock shared and
    /// releases it, then takes the database's write lock and rolls it back
    /// (STORAGE §8). Since a producer takes the staging lock at its first
    /// staged body only, this is what tells a store whose lock is out of
    /// reach before the first write rather than at it.
    ///
    /// A collector holding the staging lock is [`PimdirError::Busy`],
    /// answered at once rather than waited out; a database it cannot write
    /// is the error SQLite answers ([`PimdirError::Sql`], or
    /// [`PimdirError::Busy`] past the busy timeout). A producer whose
    /// staging window is open holds the lock already and probes the
    /// database alone. Nothing enters objects/ and no row is written.
    pub fn probe(&self) -> Result<(), PimdirError> {
        if self.staging.borrow().lock.is_none() {
            drop(PimdirLock::try_stage(&self.dir)?);
        }
        self.conn
            .execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
            .map_err(busy_or_sql)?;
        Ok(())
    }

    /// The content hash of a whole body (§5).
    pub fn hash(&self, bytes: &[u8]) -> PimdirHash {
        self.blobs.hash(bytes)
    }

    /// An incremental hasher (§5).
    pub fn hasher(&self) -> PimdirHasher {
        self.blobs.hasher()
    }

    /// The blob directory, read-only: a body enters it through
    /// [`stage_body`](Self::stage_body) or [`blob_writer`](Self::blob_writer).
    pub fn blobs(&self) -> PimdirBlobs {
        self.blobs.clone()
    }

    /// Hashes a body under the store's algorithm and writes it to the
    /// blob tree inside this producer's staging window (§8), answering
    /// the object [`enqueue`](Self::enqueue) takes. A collector cannot
    /// run until a row of this producer pins the body, or this handle
    /// drops, so the body reaches the row that pins it.
    pub fn stage_body(&self, bytes: &[u8]) -> Result<PimdirObject, PimdirError> {
        let object = self.stage()?.stage_body(bytes)?;
        self.staging
            .borrow_mut()
            .unpinned
            .insert(object.hash.clone());
        Ok(object)
    }

    /// A streaming writer for a body too large to hold whole, as
    /// [`stage_body`](Self::stage_body): it holds the staging lock until it
    /// commits, and its commit answers the object. The window it opens
    /// stays open until this producer drops, the body's hash being the
    /// writer's to know.
    pub fn blob_writer(&self) -> Result<PimdirBlobWriter, PimdirError> {
        let writer = self.stage()?.writer()?;
        self.staging.borrow_mut().streamed = true;
        Ok(writer)
    }

    /// Binds this producer to an account (§9.2).
    pub fn for_account(mut self, account: impl Into<String>) -> Self {
        self.account = Some(account.into());
        self
    }

    /// Appends one action to a collection's queue (§15.1), answering the
    /// row's handle, its id under the store's identity (§4.5), and the
    /// partial supports the gate passed the action with:
    /// `ensure_collection`, at most one object upsert for the body the
    /// caller staged through [`stage_body`](Self::stage_body) and passes as
    /// `object`, hash and size together, the pin of the hash the action
    /// names, and the insert. SQLite stamps `created_at`. A body the store
    /// already indexes may be passed again or left out.
    ///
    /// An action whose payload its schema under payloads/ refuses (§15.3),
    /// an `add` without its `object` or a flag set never read among them,
    /// is [`PimdirError::Action`] naming the member, and nothing is
    /// written. The action then passes the producer's gate of §15.6, once:
    /// one a declared source does not support is
    /// [`PimdirError::Unsupported`], an intent without a performer
    /// [`PimdirError::NoPerformer`] or [`PimdirError::Ambiguous`], and the
    /// partial supports it passes with are answered, each worth showing.
    /// [`check`](Self::check) runs the gate alone, for a frontend showing
    /// them before the user confirms; the owner's backstop runs it again
    /// before it applies the action.
    pub fn enqueue(
        &mut self,
        collection: &str,
        action: &PimdirAction,
        object: Option<&PimdirObject>,
    ) -> Result<PimdirEnqueued, PimdirError> {
        self.append(collection, action, object, None, None)
    }

    /// Appends an `add` creating an item under `link_id` (§15.1, §15.3),
    /// as [`enqueue`](Self::enqueue) does with the body
    /// [`stage_body`](Self::stage_body) answered as `object`.
    ///
    /// Refuses, appending nothing, a link id the drain would park: one a
    /// live item of the collection holds (`live_item_for_link`) and no
    /// pending `remove` or `move` withdraws, or one a pending `add` there
    /// names, as [`PimdirError::Duplicate`]. The check and the append are
    /// one transaction, so two producers never both pass it.
    pub fn enqueue_add(
        &mut self,
        collection: &str,
        link_id: &PimdirLinkId,
        flags: PimdirFlags,
        object: Option<&PimdirObject>,
        supersedes: Option<PimdirSupersedes>,
    ) -> Result<PimdirEnqueued, PimdirError> {
        let action = PimdirAction::Add {
            link_id: Some(link_id.clone()),
            flags,
            object: object.map(|object| object.hash.clone()),
            supersedes,
        };
        self.append(collection, &action, object, None, Some(link_id))
    }

    /// Stages `body` and appends the action `action` builds from its hash
    /// as one step (§15.1), answering what [`enqueue`](Self::enqueue)
    /// does, the partial supports read with the body in hand: the gate of
    /// §15.6 and, for an `add`, the duplicate check of
    /// [`enqueue_add`](Self::enqueue_add) run on the bytes in hand before
    /// anything reaches the blob tree, so a refused write leaves no body
    /// behind. An `add` naming no link id is checked under the key the
    /// owner derives from the body (Annex A). The duplicate check, the
    /// blob write and the append are one transaction.
    ///
    /// Into a calendar or an address book, every property `X-PIMDIR-` names
    /// is removed from `body` first (STORAGE §18), so no instruction to a
    /// performer enters the queue unasked: the action is built from the
    /// stripped body's hash, and a body of another kind is queued whole.
    /// A body whose instructions are the user's own ask is
    /// [`enqueue_user_body`](Self::enqueue_user_body)'s.
    ///
    /// The calls staging first ([`stage_body`](Self::stage_body), then
    /// [`enqueue`](Self::enqueue) or [`enqueue_add`](Self::enqueue_add))
    /// take the body as given, and leave a refused write's body unpinned
    /// in the tree, for the collector.
    pub fn enqueue_with_body(
        &mut self,
        collection: &str,
        body: &[u8],
        action: impl FnOnce(PimdirHash) -> PimdirAction,
    ) -> Result<PimdirEnqueued, PimdirError> {
        let body = match write::kind_of(&self.conn, collection)?.as_str() {
            "text/calendar" | "text/vcard" => Cow::Owned(summary::strip_instructions(body)),
            _ => Cow::Borrowed(body),
        };
        self.enqueue_user_body(collection, &body, action)
    }

    /// [`enqueue_with_body`](Self::enqueue_with_body) keeping `body` whole,
    /// for a resource the user wrote as it stands or whose `X-PIMDIR-`
    /// properties they asked for (an online meeting they ticked, STORAGE
    /// §18, Annex B.1), never for an invitation, an imported file or a
    /// resource copied from a message.
    pub fn enqueue_user_body(
        &mut self,
        collection: &str,
        body: &[u8],
        action: impl FnOnce(PimdirHash) -> PimdirAction,
    ) -> Result<PimdirEnqueued, PimdirError> {
        let object = PimdirObject {
            hash: self.hash(body),
            size: body.len(),
        };
        let action = action(object.hash.clone());
        let fresh = self.fresh(collection, &action, Some(body))?;
        let action = keyed(action, fresh.as_ref());
        self.append(
            collection,
            &action,
            Some(&object),
            Some(body),
            fresh.as_ref(),
        )
    }

    /// Appends several actions in one transaction (§15.1), all of them or
    /// none, in the order given, which their ids keep: each on the terms
    /// of [`enqueue`](Self::enqueue), its payload typed, the gate of
    /// §15.6 run once on it, an `add` checked as
    /// [`enqueue_add`](Self::enqueue_add) checks it, its body stored and
    /// pinned with its row. Answers, per action and in order, the row's
    /// handle and the partial supports its gate passed it with.
    ///
    /// The first action refused refuses the batch with its error, nothing
    /// appended and no body written: an action is gated, and an `add`
    /// checked, over the store as the actions before it in the batch
    /// leave its queue (a performer one of them chose, a key one of them
    /// takes), and every body given in hand reaches the blob tree only
    /// once the last action passed. The staging lock is held across them
    /// all (§8), until the transaction commits.
    ///
    /// An `add` is checked under the key it states, or the one the owner
    /// derives from the body given in hand.
    pub fn enqueue_batch(
        &mut self,
        batch: &[PimdirEnqueue<'_>],
    ) -> Result<Vec<PimdirEnqueued>, PimdirError> {
        let mut keyed_actions = Vec::with_capacity(batch.len());
        for enqueue in batch {
            let fresh = self.fresh(enqueue.collection, &enqueue.action, enqueue.body)?;
            keyed_actions.push((keyed(enqueue.action.clone(), fresh.as_ref()), fresh));
        }

        let mut queued = Vec::with_capacity(batch.len());
        for (enqueue, (action, fresh)) in batch.iter().zip(&keyed_actions) {
            let object = match (enqueue.body, &enqueue.object) {
                (Some(body), _) => {
                    let object = PimdirObject {
                        hash: self.hash(body),
                        size: body.len(),
                    };
                    if enqueue.action.object_hash() != Some(&object.hash) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "Body given for a {} hashes to {}, not to the object it names",
                                enqueue.action.kind(),
                                object.hash.0
                            ),
                        )
                        .into());
                    }
                    Some(object)
                }
                (None, object) => object.clone(),
            };
            queued.push(PimdirQueued {
                collection: enqueue.collection,
                action,
                object,
                body: enqueue.body,
                fresh: fresh.clone(),
            });
        }

        self.append_batch(&queued)
    }

    /// The key an `add` is checked under before it is appended (§15.3):
    /// the one it states, else the one the owner derives from the body
    /// in hand (Annex A); `None` for any other action, and for an `add`
    /// stating none whose body is not in hand. A stated `hash:` key the
    /// body in hand does not give is [`PimdirError::HashKeyMismatch`].
    fn fresh(
        &self,
        collection: &str,
        action: &PimdirAction,
        body: Option<&[u8]>,
    ) -> Result<Option<PimdirLinkId>, PimdirError> {
        Ok(match (action, body) {
            (
                PimdirAction::Add {
                    link_id: Some(link_id),
                    ..
                },
                Some(body),
            ) if link_id.as_str().starts_with("hash:") && *link_id != summary::hash_key(body) => {
                return Err(PimdirError::HashKeyMismatch {
                    collection: collection.to_string(),
                    link_id: link_id.0.clone(),
                });
            }
            (
                PimdirAction::Add {
                    link_id: Some(link_id),
                    ..
                },
                _,
            ) => Some(link_id.clone()),
            (PimdirAction::Add { link_id: None, .. }, Some(body)) => {
                let kind = write::kind_of(&self.conn, collection)?;
                summary::derive(&kind, body).map(|derived| derived.link_id)
            }
            _ => None,
        })
    }

    /// The enqueue transaction of one action, refusing an add whose
    /// `fresh` link id is taken first when one is given; `body`, the bytes
    /// of `object` when the caller has not staged them, is gated in hand
    /// and written once every check passed.
    fn append(
        &mut self,
        collection: &str,
        action: &PimdirAction,
        object: Option<&PimdirObject>,
        body: Option<&[u8]>,
        fresh: Option<&PimdirLinkId>,
    ) -> Result<PimdirEnqueued, PimdirError> {
        let queued = PimdirQueued {
            collection,
            action,
            object: object.cloned(),
            body,
            fresh: fresh.cloned(),
        };
        let mut appended = self.append_batch(slice::from_ref(&queued))?;
        Ok(appended.pop().expect("one row per action appended"))
    }

    /// The enqueue transaction (§15.1): every action of `batch` appended
    /// in order, or none. Answers each row's handle and the partial
    /// supports the gate passed its action with.
    ///
    /// The staging lock is held across whatever bodies the actions name
    /// (§8), until the transaction commits: a body this producer staged
    /// holds it already, one given in hand takes it for the write, and
    /// one named by its hash alone, which the store held when the caller
    /// read it, takes it and is verified against its name under it before
    /// a row pins it, so a collector never takes the body between the
    /// two. A named body the blob directory does not hold is
    /// [`PimdirError::Io`], kind [`NotFound`](io::ErrorKind::NotFound),
    /// one failing its name the failure a write meeting it answers
    /// ([`InvalidData`](io::ErrorKind::InvalidData), naming it), and
    /// nothing is queued. The lock file held is checked to be the one
    /// still at its path before the transaction
    /// ([`PimdirError::LockReplaced`], §8). An append that fails closes a
    /// window it alone opened.
    fn append_batch(
        &mut self,
        batch: &[PimdirQueued<'_>],
    ) -> Result<Vec<PimdirEnqueued>, PimdirError> {
        let appended = self.append_batch_held(batch);
        if appended.is_err() {
            self.pinned(None);
        }
        appended
    }

    /// [`append_batch`](Self::append_batch), leaving the window open when
    /// it fails.
    fn append_batch_held(
        &mut self,
        batch: &[PimdirQueued<'_>],
    ) -> Result<Vec<PimdirEnqueued>, PimdirError> {
        let mut payloads = Vec::with_capacity(batch.len());
        for queued in batch {
            // NOTE: a set the store cannot hold is refused before the
            // gate, never queued for the drain to park (STORAGE §13).
            if let PimdirAction::Add { flags, .. } | PimdirAction::SetFlags { flags, .. } =
                queued.action
                && let Some(flag) = flags.invalid()
            {
                return Err(PimdirError::Flag(flag.into()));
            }
            if let PimdirAction::SetFlags {
                base: Some(base), ..
            } = queued.action
                && let Some(flag) = base.invalid()
            {
                return Err(PimdirError::Flag(flag.into()));
            }
            // NOTE: a payload its schema refuses is never queued for the
            // drain to park (§15.3); one unknown to this crate, a later
            // program's version or an application's own action, is queued
            // as it stands.
            let payload = codec::action_to_payload(queued.action);
            codec::action_from_payload(queued.action.kind(), &payload)?;
            payloads.push(payload);
        }

        // NOTE: the bodies the batch carries in hand, which a later
        // action of it may name by hash before any reaches the tree.
        let in_hand: BTreeMap<&PimdirHash, &[u8]> = batch
            .iter()
            .filter_map(|queued| Some((&queued.object.as_ref()?.hash, queued.body?)))
            .collect();

        // NOTE: before the transaction, so waiting out a collector never
        // holds the write lock it needs.
        for queued in batch {
            // NOTE: the body a row pins, or the one an object row is
            // written for: either is a `pin_object` or a `store_object`
            // the lock is held across (§8).
            let named = queued
                .action
                .object_hash()
                .or(queued.object.as_ref().map(|object| &object.hash));
            match (queued.body, named) {
                (Some(_), _) => {
                    self.hold()?;
                }
                (None, Some(named)) if !in_hand.contains_key(named) && !self.staged(named) => {
                    self.hold()?;
                    match self.blobs.check(named)? {
                        // NOTE: a name kept as found is flushed all the
                        // same before its row commits: the entry may be
                        // another writer's, moved and not flushed yet
                        // (§5).
                        PimdirBlobCheck::Sound => self.blobs.flush_held(named)?,
                        PimdirBlobCheck::Failing => return Err(blobs::held(named).into()),
                        PimdirBlobCheck::Missing => {
                            return Err(io::Error::new(
                                io::ErrorKind::NotFound,
                                format!("Body {} is not in the blob directory", named.0),
                            )
                            .into());
                        }
                    }
                }
                (None, _) => (),
            }
        }
        // NOTE: held from here until the commit, whatever closes the
        // window meanwhile (§8).
        let window = self.staging.borrow().lock.clone();
        if let Some(window) = &window {
            window.verify()?;
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(busy_or_sql)?;
        let mut rows = Vec::with_capacity(batch.len());
        for (queued, payload) in batch.iter().zip(&payloads) {
            let collection = queued.collection;
            let hash = queued.action.object_hash();
            let body = queued
                .body
                .or_else(|| hash.and_then(|hash| in_hand.get(hash).copied()));
            let partial = capability::gate(&tx, &self.blobs, collection, queued.action, body)?;
            if let Some(link_id) = &queued.fresh
                && let Some(existing) = duplicate(&tx, collection, link_id)?
            {
                return Err(PimdirError::Duplicate {
                    collection: collection.to_string(),
                    link_id: link_id.0.clone(),
                    existing,
                });
            }

            tx.execute_cached(
                sql::ENSURE_COLLECTION,
                named_params! { ":collection": collection, ":account": self.account.as_deref() },
            )?;
            if let Some(object) = &queued.object {
                tx.execute_cached(
                    sql::STORE_OBJECT,
                    named_params! { ":hash": object.hash.0, ":size": object.size as i64 },
                )?;
            }
            if let Some(hash) = hash {
                tx.execute_cached(sql::PIN_OBJECT, named_params! { ":hash": hash.0 })?;
            }
            tx.execute_cached(
                sql::ENQUEUE_ACTION,
                named_params! {
                    ":producer": self.producer,
                    ":collection": collection,
                    ":action": queued.action.kind(),
                    ":payload": payload,
                    ":target_collection": queued.action.target_collection().map(|to| to.0.as_str()),
                    ":object_hash": hash.map(|h| h.0.as_str()),
                },
            )?;
            rows.push((tx.last_insert_rowid(), partial, queued.fresh.clone()));
        }

        // NOTE: once every action passed, so a batch refused stages
        // nothing, and before the commit, under this producer's staging
        // lock: no row naming a body lands before its file (§5, §8).
        for (hash, body) in &in_hand {
            self.blobs.write(hash, body)?;
        }
        // NOTE: read in the transaction that drew the ids, so the handles
        // name the store the rows are in (§4.5, §15.4).
        let store = store_identity(&tx)?;
        tx.commit().map_err(busy_or_sql)?;
        drop(window);

        self.pinned(None);
        for queued in batch {
            self.pinned(queued.action.object_hash());
        }
        Ok(rows
            .into_iter()
            .map(|(id, partial, link_id)| PimdirEnqueued {
                handle: PimdirActionHandle {
                    id,
                    store: Some(store.clone()),
                },
                partial,
                link_id,
            })
            .collect())
    }

    /// Runs an action through the gate of §15.6 without enqueueing it,
    /// returning the partial supports it passes with.
    pub fn check(
        &self,
        collection: &str,
        action: &PimdirAction,
    ) -> Result<Vec<PimdirPartial>, PimdirError> {
        capability::gate(&self.conn, &self.blobs, collection, action, None)
    }

    /// Resolves who performs an intent capability anchored on `collection`
    /// (§15.6): `chosen` when the user named a candidate for this action,
    /// else the single candidate, else the recorded choice. An intent
    /// addressing an item is anchored on the item's collection.
    pub fn performer(
        &self,
        collection: &str,
        capability: &str,
        chosen: Option<&str>,
    ) -> Result<String, PimdirError> {
        capability::resolve_performer(&self.conn, collection, capability, chosen)
    }

    /// What every source syncing `collection` can do there (§15.6).
    pub fn capabilities(
        &self,
        collection: &str,
    ) -> Result<Vec<PimdirSourceCapabilities>, PimdirError> {
        capability::at_collection(&self.conn, collection)
    }

    /// The collection's pending actions in append order, the producer's
    /// read-your-writes overlay (§15.4).
    pub fn pending_actions(
        &self,
        collection: &str,
    ) -> Result<Vec<PimdirPendingAction>, PimdirError> {
        pending_actions(&self.conn, Some(collection))
    }

    /// Where the row an [`enqueue`](Self::enqueue) answered the handle of
    /// stands (§15.4): pending, parked, applied with the item an `add`
    /// created, found nowhere, or [`Reset`](PimdirActionStatus::Reset)
    /// when the store is no longer the one the handle was answered in
    /// (§4.5). A bare id is followed unchecked.
    pub fn action_status(
        &self,
        action: impl Into<PimdirActionHandle>,
    ) -> Result<PimdirActionStatus, PimdirError> {
        action_status(&self.conn, &action.into())
    }

    /// Enqueues a `collection-create` (Annex B.2): a collection `name`
    /// created on the performer's server under `parent`, or at the top
    /// level anchored on `anchor`, a collection of the account and kind
    /// the new one takes. The performer is `chosen` when the user named a
    /// candidate, else resolved as [`performer`](Self::performer) does,
    /// and written into the payload. Returns the row's handle; the
    /// collection arrives with the performer's next sync, labelled `name`.
    pub fn enqueue_collection_create(
        &mut self,
        anchor: &str,
        name: &str,
        parent: Option<&str>,
        chosen: Option<&str>,
    ) -> Result<PimdirEnqueued, PimdirError> {
        let anchor = parent.unwrap_or(anchor);
        let create = PimdirCollectionCreate {
            source: self.performer(anchor, COLLECTION_CREATE, chosen)?,
            name: name.to_string(),
            parent: parent.map(PimdirCollectionId::from),
        };
        let action = create.to_action()?;
        self.enqueue(anchor, &action, None)
    }

    /// Enqueues a `collection-rename` (Annex B.2): `collection` renamed
    /// `name` on the performer's server, its parent and items kept. The
    /// performer is resolved at `collection` as
    /// [`enqueue_collection_create`](Self::enqueue_collection_create)
    /// resolves it. Returns the row's handle; the new name arrives with the
    /// performer's next sync.
    pub fn enqueue_collection_rename(
        &mut self,
        collection: &str,
        name: &str,
        chosen: Option<&str>,
    ) -> Result<PimdirEnqueued, PimdirError> {
        let rename = PimdirCollectionRename {
            source: self.performer(collection, COLLECTION_RENAME, chosen)?,
            name: name.to_string(),
        };
        let action = rename.to_action()?;
        self.enqueue(collection, &action, None)
    }

    /// Enqueues a `collection-delete` (Annex B.2): `collection` deleted
    /// on the performer's server with its items, never with another
    /// collection. Returns the row's handle; the deletion arrives with the
    /// performer's next sync, the store removing no item for it.
    pub fn enqueue_collection_delete(
        &mut self,
        collection: &str,
        chosen: Option<&str>,
    ) -> Result<PimdirEnqueued, PimdirError> {
        let delete = PimdirCollectionDelete {
            source: self.performer(collection, COLLECTION_DELETE, chosen)?,
        };
        let action = delete.to_action()?;
        self.enqueue(collection, &action, None)
    }
}

/// One action of a batch [`PimdirProducer::enqueue_batch`] appends
/// (§15.1): the collection it is queued on, the action, and its body
/// where it carries one, either staged before
/// ([`staged`](Self::staged)) or given in hand ([`body`](Self::body)).
#[derive(Clone, Debug)]
pub struct PimdirEnqueue<'a> {
    collection: &'a str,
    action: PimdirAction,
    object: Option<PimdirObject>,
    body: Option<&'a [u8]>,
}

impl<'a> PimdirEnqueue<'a> {
    /// `action` on `collection`, naming no body, or one the store
    /// already indexes.
    pub fn new(collection: &'a str, action: PimdirAction) -> Self {
        Self {
            collection,
            action,
            object: None,
            body: None,
        }
    }

    /// The object [`PimdirProducer::stage_body`] answered for the body
    /// the action names, so its row is written with its size.
    pub fn staged(mut self, object: PimdirObject) -> Self {
        self.object = Some(object);
        self
    }

    /// The bytes of the body the action names, not staged yet: gated in
    /// hand and written to the blob tree only once the whole batch
    /// passed, so a batch refused leaves no body behind. Bytes hashing to
    /// another name than the action's object refuse the batch.
    pub fn body(mut self, body: &'a [u8]) -> Self {
        self.body = Some(body);
        self
    }
}

/// One action as the enqueue transaction appends it.
struct PimdirQueued<'a> {
    collection: &'a str,
    action: &'a PimdirAction,
    /// The object row to write, when the caller knows the body's size.
    object: Option<PimdirObject>,
    /// The body's bytes when they are not staged yet.
    body: Option<&'a [u8]>,
    /// The key an `add` is checked under, `None` for no check.
    fresh: Option<PimdirLinkId>,
}

/// What an enqueue queued (§15.1, §15.6).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirEnqueued {
    /// The row's handle, which [`PimdirProducer::action_status`] follows.
    pub handle: PimdirActionHandle,
    /// The partial supports the action passed the gate with (§15.6), each
    /// worth showing: the action is queued whatever they say.
    pub partial: Vec<PimdirPartial>,
    /// The key an `add` was checked under (§15.3), the one it states or
    /// the one the owner derives from its body in hand; `None` for any
    /// other action and for an `add` whose body was not in hand.
    pub link_id: Option<PimdirLinkId>,
}

impl From<PimdirEnqueued> for PimdirActionHandle {
    fn from(enqueued: PimdirEnqueued) -> Self {
        enqueued.handle
    }
}

impl From<&PimdirEnqueued> for PimdirActionHandle {
    fn from(enqueued: &PimdirEnqueued) -> Self {
        enqueued.handle.clone()
    }
}

/// Where one queue row stands (§15.4), read by the id its enqueue
/// answered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PimdirActionStatus {
    /// Waiting for the owner's next drain.
    Pending {
        /// The collection it was queued on.
        collection: String,
        /// The raw action kind.
        kind: String,
        /// Apply attempts so far.
        attempts: i64,
    },
    /// Refused by the owner, kept with its error until somebody cancels
    /// or retries it.
    Parked {
        /// The collection it was queued on.
        collection: String,
        /// The raw action kind.
        kind: String,
        /// Apply attempts before parking.
        attempts: i64,
        /// The failure that parked it.
        error: String,
    },
    /// An intent whose outcome is unknown (§15.2, §15.4): its performer
    /// sent the request and cannot tell whether it took effect, so it is
    /// neither performed nor failed, and a frontend shows it as such.
    /// Parked under the reserved prefix `unconfirmed: `, which this state
    /// is read from; no drain retries it, and it leaves by its
    /// performer's acknowledgement, a person's retry or a cancellation.
    Unconfirmed {
        /// The collection it was queued on.
        collection: String,
        /// The raw action kind.
        kind: String,
        /// Perform attempts so far.
        attempts: i64,
        /// What its performer recorded after the reserved prefix.
        detail: String,
    },
    /// Applied by the owner, or an intent it performed and acknowledged,
    /// its receipt kept.
    Applied {
        /// The RFC 3339 instant it was applied at.
        applied_at: String,
        /// The collection it was queued on, following its rename; `None`
        /// once that collection is gone, a `collection-delete` applied
        /// included (§15.4).
        collection: Option<String>,
        /// The item the row acted on: the one a `set-flags`, a
        /// `set-property`, an `update` or a `remove` names, the one an
        /// `add` created, or a `move` or a `copy` left in its target; or
        /// the item an acknowledged intent left when its performer knew it;
        /// `None` otherwise.
        seq: Option<i64>,
        /// The refusals standing on that item (`load_receipt_refusals`,
        /// §15.4): a source whose remote refused the change the row led to
        /// for good, with its reason, which a frontend shows as applied
        /// and refused by that source. Empty when none stands.
        refusals: Vec<PimdirReceiptRefusal>,
    },
    /// In neither the queue nor the receipts: withdrawn by request, or
    /// applied or performed before its receipt was pruned.
    Unknown,
    /// The store is no longer the one the handle was answered in, its id
    /// or its incarnation another (§4.5): a restored copy, where the id
    /// may name another row or none, so nothing is read of it. What the
    /// producer queued is to be read again from the store as it stands.
    Reset,
}

/// The store's identity (`load_change_cursor`, §4.5), which a handle is
/// answered under and checked against.
pub(crate) fn store_identity(conn: &Connection) -> Result<PimdirStoreIdentity, PimdirError> {
    Ok(conn.query_row_cached(sql::LOAD_CHANGE_CURSOR, [], |r| {
        Ok(PimdirStoreIdentity {
            store_id: r.get(2)?,
            incarnation: r.get(3)?,
        })
    })?)
}

/// Reads where the row `action` names stands: the store's identity
/// against the handle's, then `load_action`, then `load_receipt`.
pub(crate) fn action_status(
    conn: &Connection,
    action: &PimdirActionHandle,
) -> Result<PimdirActionStatus, PimdirError> {
    if action.store.is_some() && !action.names(&store_identity(conn)?) {
        return Ok(PimdirActionStatus::Reset);
    }
    let id = action.id;

    let queued = conn
        .query_row_cached(sql::LOAD_ACTION, named_params! { ":id": id }, |r| {
            Ok((
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })
        .optional()?;
    if let Some((collection, kind, attempts, error)) = queued {
        return Ok(match error {
            None => PimdirActionStatus::Pending {
                collection,
                kind,
                attempts,
            },
            Some(error) if codec::unconfirmed(&error).is_some() => {
                PimdirActionStatus::Unconfirmed {
                    collection,
                    kind,
                    attempts,
                    detail: codec::unconfirmed(&error).unwrap_or_default().to_string(),
                }
            }
            Some(error) => PimdirActionStatus::Parked {
                collection,
                kind,
                attempts,
                error,
            },
        });
    }

    let receipt = conn
        .query_row_cached(sql::LOAD_RECEIPT, named_params! { ":id": id }, |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((applied_at, collection, seq)) = receipt else {
        return Ok(PimdirActionStatus::Unknown);
    };
    Ok(PimdirActionStatus::Applied {
        applied_at,
        collection,
        seq,
        refusals: receipt_refusals(conn, id)?,
    })
}

/// A refusal standing on the item an applied queue row acted on (§15.4,
/// SYNC §5), as `load_receipt_refusals` reads it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirReceiptRefusal {
    /// The collection filing the item there, the target of a `move`.
    pub collection: String,
    /// The source whose remote refused the change.
    pub source: String,
    /// The text the remote gave, scrubbed (§18).
    pub reason: String,
    /// The RFC 3339 instant the refusal was recorded at.
    pub refused_at: String,
}

/// A refusal standing in a collection (§14.1, SYNC §5), as `list_refusals`
/// reads it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirRefusalRow {
    /// The public id of the item refused.
    pub seq: i64,
    /// The source whose remote refused the change.
    pub source: String,
    /// The handle the change was pushed for, a provisional one for a
    /// create.
    pub handle: String,
    /// The text the remote gave, scrubbed (§18).
    pub reason: String,
    /// The idempotency key of the refused change (SYNC §4), which the
    /// engine holds.
    pub key: String,
    /// The RFC 3339 instant the refusal was recorded at.
    pub refused_at: String,
}

/// The refusals standing on the item the applied row `id` acted on
/// (`load_receipt_refusals`, §15.4).
pub(crate) fn receipt_refusals(
    conn: &Connection,
    id: i64,
) -> Result<Vec<PimdirReceiptRefusal>, PimdirError> {
    Ok(rows(
        conn,
        sql::LOAD_RECEIPT_REFUSALS,
        named_params! { ":id": id },
        |r| {
            Ok(PimdirReceiptRefusal {
                collection: r.get(0)?,
                source: r.get(1)?,
                reason: r.get(2)?,
                refused_at: r.get(3)?,
            })
        },
    )?)
}

/// Every refusal standing in `collection` (`list_refusals`, §14.1).
pub(crate) fn refusals(
    conn: &Connection,
    collection: &str,
) -> Result<Vec<PimdirRefusalRow>, PimdirError> {
    Ok(rows(
        conn,
        sql::LIST_REFUSALS,
        named_params! { ":collection": collection },
        |r| {
            Ok(PimdirRefusalRow {
                seq: r.get(0)?,
                source: r.get(1)?,
                handle: r.get(2)?,
                reason: r.get(3)?,
                key: r.get(4)?,
                refused_at: r.get(5)?,
            })
        },
    )?)
}

/// One pending queue row, in append order (§15.4).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirPendingAction {
    /// The row's global append id.
    pub id: i64,
    /// The RFC 3339 instant SQLite stamped the row with.
    pub created_at: String,
    /// The enqueuing process, diagnostic only.
    pub producer: String,
    /// The collection the action addresses.
    pub collection: String,
    /// The decoded action.
    pub action: PimdirAction,
    /// Apply attempts so far.
    pub attempts: i64,
}

/// One parked queue row (§15.2).
///
/// An action the owner judged permanently unappliable, left for
/// operators.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirParkedAction {
    /// The row's global append id.
    pub id: i64,
    /// The RFC 3339 instant SQLite stamped the row with.
    pub created_at: String,
    /// The enqueuing process, diagnostic only.
    pub producer: String,
    /// The target collection.
    pub collection: String,
    /// The raw action kind.
    pub action: String,
    /// The raw versioned JSON payload.
    pub payload: String,
    /// Apply attempts before parking.
    pub attempts: i64,
    /// The failure that parked the row.
    pub error: String,
}

impl PimdirParkedAction {
    /// What the row's performer recorded when the row is an intent whose
    /// outcome is unknown (§15.2), the text after the reserved prefix
    /// `unconfirmed: `; `None` for a row parked on a failure.
    pub fn unconfirmed(&self) -> Option<&str> {
        codec::unconfirmed(&self.error)
    }
}

/// What a drain pass did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirDrainReport {
    /// Actions applied and deleted from the queue.
    pub applied: usize,
    /// Actions parked with an error.
    pub parked: usize,
    /// Actions this owner could not perform, left pending for one that can.
    pub skipped: usize,
    /// Actions the environment failed, left pending for the next pass.
    pub retried: usize,
    /// The bodies a collection's conflict policy did not adopt while an
    /// applied action was written (SYNC §9), each kept as a retained item
    /// beside the one it lost to: nothing else reports them.
    pub overruled: Vec<PimdirDrainOverruled>,
}

/// A body kept aside while the drain applied a row (SYNC §9).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirDrainOverruled {
    /// The applied row.
    pub id: i64,
    /// The collection holding the retained item.
    pub collection: String,
    /// The retained item's key, minted for the body kept.
    pub link_id: PimdirLinkId,
}

/// Reads pending rows, a collection's or every collection's, decoding
/// each payload strictly. A row whose action, or whose payload version,
/// this crate does not know is listed as [`PimdirAction::Unknown`], its
/// payload verbatim (§15.4): somebody's write a reader cannot show, never
/// one it may hide, which the drain leaves pending for a later owner. A
/// malformed one, which the drain parks, is listed the same way until it
/// does, its kind and payload verbatim beside the rows that decode: a
/// reader tells it apart by [`codec::payload_outcome`] and names its error
/// by [`codec::action_from_payload`].
pub(crate) fn pending_actions(
    conn: &Connection,
    collection: Option<&str>,
) -> Result<Vec<PimdirPendingAction>, PimdirError> {
    Ok(pending_rows(conn, collection)?
        .into_iter()
        .map(PimdirQueueRow::listed)
        .collect())
}

/// The pending moves and copies other collections queued into `target`
/// (`load_pending_arrivals`, §15.4), in append order, a row that does not
/// decode listed as [`pending_actions`] lists it.
pub(crate) fn pending_arrivals(
    conn: &Connection,
    target: &str,
) -> Result<Vec<PimdirPendingAction>, PimdirError> {
    let found = rows(
        conn,
        sql::LOAD_PENDING_ARRIVALS,
        named_params! { ":collection": target },
        |r| {
            Ok(PimdirQueueRow {
                id: r.get(0)?,
                created_at: r.get(1)?,
                producer: r.get(2)?,
                collection: r.get(3)?,
                action: r.get(4)?,
                payload: r.get(5)?,
                target_collection: Some(target.to_string()),
                object_hash: r.get(6)?,
                attempts: r.get(7)?,
            })
        },
    )?;
    Ok(found.into_iter().map(PimdirQueueRow::listed).collect())
}

/// Reads every pending row for an overlay (§15.4): a row whose payload
/// does not decode is left out, the drain being what parks it.
pub(crate) fn overlaid_actions(conn: &Connection) -> Result<Vec<PimdirPendingAction>, PimdirError> {
    Ok(pending_rows(conn, None)?
        .into_iter()
        .filter_map(|row| row.decode().ok())
        .collect())
}

/// One raw pending row, the payload undecoded so a malformed one parks
/// rather than failing the pass.
struct PimdirQueueRow {
    id: i64,
    created_at: String,
    producer: String,
    collection: String,
    action: String,
    payload: String,
    /// The collection a move, a copy or a superseding add targets, which
    /// the owner reads in place of the payload's (§15.3).
    target_collection: Option<String>,
    object_hash: Option<String>,
    attempts: i64,
}

impl PimdirQueueRow {
    /// The row's action, its payload decoded and its target read from
    /// `target_collection` where the row holds one (§15.3): a rename
    /// followed the column, never the payload. An intent's body is the
    /// row's `object_hash`, which its payload never names.
    fn action(&self) -> Result<PimdirAction, PimdirActionError> {
        let mut action = codec::action_from_payload(&self.action, &self.payload)?;
        if let Some(target) = &self.target_collection {
            action.retarget(PimdirCollectionId(target.clone()));
        }
        if let PimdirAction::Unknown { object_hash, .. } = &mut action {
            *object_hash = self.object_hash.clone().map(PimdirHash);
        }
        Ok(action)
    }

    /// The row with its action decoded.
    fn decode(&self) -> Result<PimdirPendingAction, PimdirActionError> {
        Ok(PimdirPendingAction {
            id: self.id,
            created_at: self.created_at.clone(),
            producer: self.producer.clone(),
            collection: self.collection.clone(),
            action: self.action()?,
            attempts: self.attempts,
        })
    }

    /// The row as a listing shows it (§15.4): decoded, or as
    /// [`PimdirAction::Unknown`] with its kind and payload verbatim.
    fn listed(self) -> PimdirPendingAction {
        match self.decode() {
            Ok(action) => action,
            Err(err) => {
                debug!("pending row {} lists opaque: {err}", self.id);
                PimdirPendingAction {
                    id: self.id,
                    created_at: self.created_at,
                    producer: self.producer,
                    collection: self.collection,
                    action: PimdirAction::Unknown {
                        kind: self.action,
                        payload: self.payload,
                        object_hash: self.object_hash.map(PimdirHash),
                    },
                    attempts: self.attempts,
                }
            }
        }
    }
}

/// The pending rows in append order, undecoded: one collection's for a
/// reader's overlay, every collection's for the drain (§15.2), which
/// keeps the order a producer relied on across collections.
fn pending_rows(
    conn: &Connection,
    collection: Option<&str>,
) -> Result<Vec<PimdirQueueRow>, PimdirError> {
    match collection {
        Some(collection) => Ok(rows(
            conn,
            sql::LOAD_PENDING_ACTIONS,
            named_params! { ":collection": collection },
            |r| {
                Ok(PimdirQueueRow {
                    id: r.get(0)?,
                    created_at: r.get(1)?,
                    producer: r.get(2)?,
                    collection: collection.to_string(),
                    action: r.get(3)?,
                    payload: r.get(4)?,
                    target_collection: r.get(5)?,
                    object_hash: r.get(6)?,
                    attempts: r.get(7)?,
                })
            },
        )?),
        None => Ok(rows(conn, sql::LIST_PENDING_ACTIONS, [], |r| {
            Ok(PimdirQueueRow {
                id: r.get(0)?,
                created_at: r.get(1)?,
                producer: r.get(2)?,
                collection: r.get(3)?,
                action: r.get(4)?,
                payload: r.get(5)?,
                target_collection: r.get(6)?,
                object_hash: r.get(7)?,
                attempts: r.get(8)?,
            })
        })?),
    }
}

/// What already holds `link_id` in `collection` for a new `add` (§15.3):
/// a pending `add` naming it, else a live item no pending `remove` or
/// `move` withdraws. A pending row whose payload does not decode is left
/// out, the drain being what parks it.
fn duplicate(
    conn: &Connection,
    collection: &str,
    link_id: &PimdirLinkId,
) -> Result<Option<PimdirDuplicate>, PimdirError> {
    let pending: Vec<PimdirPendingAction> = pending_rows(conn, Some(collection))?
        .iter()
        .filter_map(|row| row.decode().ok())
        .collect();

    let queued = pending.iter().find(|queued| {
        matches!(&queued.action, PimdirAction::Add { link_id: Some(l), .. } if l == link_id)
    });
    if let Some(queued) = queued {
        return Ok(Some(PimdirDuplicate::Pending(queued.id)));
    }

    let live = conn
        .query_row_cached(
            sql::LIVE_ITEM_FOR_LINK,
            named_params! { ":collection": collection, ":link_id": link_id.0 },
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    let Some(seq) = live else {
        return Ok(None);
    };

    let withdrawn = pending.iter().any(|queued| {
        matches!(
            queued.action,
            PimdirAction::Remove { seq: s, .. } | PimdirAction::Move { seq: s, .. } if s == seq
        )
    });
    Ok((!withdrawn).then_some(PimdirDuplicate::Live(seq)))
}

/// What a drain did with one row (§15.2).
enum PimdirOutcome {
    /// Applied and its row deleted.
    Applied,
    /// It will never apply: the row parks with this reason.
    Parked(String),
    /// Not this owner's, or not this transaction's: the row is left as found.
    Skipped,
    /// It names an item no source binds, under this key: the store's alone
    /// to settle, nothing having a change to push.
    Unbound(PimdirLinkId),
}

/// The owner's drain (§15.2).
impl PimdirSourceStore {
    /// How many times an action the environment failed is retried before
    /// it parks (§15.2): a body that stays unreadable is a store failure
    /// wearing another name.
    pub const MAX_ATTEMPTS: i64 = 5;

    /// How long a receipt is kept after its row was applied (§15.4): the
    /// spec's floor, after which a drain prunes it.
    pub const RECEIPT_DAYS: i64 = 7;

    /// How many pending actions one transaction of a drain applies at
    /// most (§15.2): the bound of a run, this owner's. One commit, and so
    /// one flush, lands the run where each action took its own; the
    /// transaction spans no network I/O, and a reader waits on none of
    /// it.
    pub const RUN: usize = 64;

    /// Drains the pending actions store-wide in append order, the order a
    /// producer relied on when it queued a move and then an edit of the
    /// item where it landed: each is applied as the mutation it names and
    /// its row deleted, exactly once. A failure of the store (a refused
    /// rebind, a constraint, a malformed payload) parks the row; one this
    /// owner cannot perform, or lost the claim to, is skipped; a failure
    /// of the environment (a body unreadable) bumps the attempts and parks
    /// past [`MAX_ATTEMPTS`](Self::MAX_ATTEMPTS). None stops the rows
    /// behind it. Each applied row leaves a receipt, and the pass ends by
    /// pruning the receipts past [`RECEIPT_DAYS`](Self::RECEIPT_DAYS)
    /// (§15.4).
    ///
    /// The rows are applied in runs of at most [`RUN`](Self::RUN), each
    /// run one transaction and each action a savepoint of its own in it
    /// (§15.2): the savepoint opens, the claim runs first, the action is
    /// applied, its receipt recorded, and the savepoint released. A
    /// failed apply is rolled back to its savepoint before anything else,
    /// which restores the claimed row and undoes whatever the apply
    /// wrote, the actions applied before it standing; its park or its
    /// retry is then recorded in the run's transaction, outside the
    /// savepoint, and the run goes on with the next row. A run that does
    /// not commit applies none of its actions, each claimed row restored:
    /// its failure is the drain's, the runs committed before it standing.
    ///
    /// A parked row is listed by no drain, an intent parked
    /// `unconfirmed: ` among them (§15.2): nothing retries it but
    /// [`retry_action`](crate::client::PimdirStore::retry_action), on a
    /// person's request.
    pub fn drain(&mut self) -> Result<PimdirDrainReport, PimdirError> {
        let pending = pending_rows(&self.store.reader.conn, None)?;

        let mut report = PimdirDrainReport::default();
        for run in pending.chunks(Self::RUN) {
            let unsound = self.apply_run(run, &mut report)?;
            // NOTE: the run's transaction and its writer lock are gone,
            // so the owner takes the collector's locks to move the bodies
            // that failed their name (§7); the move checks each again.
            for hash in unsound {
                self.store.quarantine(&hash)?;
            }
        }
        // NOTE: after the pass, so the pending list is read before any
        // write of this drain (§15.2).
        self.prune_receipts()?;
        Ok(report)
    }

    /// Applies one run of pending rows in one transaction, a savepoint
    /// per action (§15.2), adding what it did to `report` once it
    /// committed. Answers the bodies an apply found failing their name,
    /// for the caller to set aside once the transaction is gone.
    fn apply_run(
        &mut self,
        run: &[PimdirQueueRow],
        report: &mut PimdirDrainReport,
    ) -> Result<Vec<PimdirHash>, PimdirError> {
        let blobs = self.store.reader.blobs();
        let lock = Arc::clone(&self.store.lock);
        let _writing = lock.writing();
        let source = self.source.clone();
        let account = self.store.account.clone();
        let mut tx = begin(&mut self.store.reader.conn, &self.store.lock)?;

        let mut ran = PimdirDrainReport::default();
        let mut unsound = Vec::new();
        for row in run {
            let action = match row.action() {
                Ok(action) => action,
                Err(err) => {
                    record_failure(&tx, row.id, Some(&err.to_string()))?;
                    ran.parked += 1;
                    continue;
                }
            };
            if let PimdirAction::Unknown { kind, payload, .. } = &action {
                // NOTE: a payload this owner does not know, its action or
                // its version, is left pending and untouched, read no
                // further and never parked (§15.2).
                if codec::payload_outcome(kind, payload) == PimdirPayloadOutcome::Unknown {
                    ran.skipped += 1;
                    continue;
                }
                match capability::backstop_intent(&tx, &row.collection, kind, payload) {
                    Err(PimdirError::Unsupported(refusal)) => {
                        record_failure(&tx, row.id, Some(&refusal.to_string()))?;
                        ran.parked += 1;
                    }
                    result => {
                        result?;
                        ran.skipped += 1;
                    }
                }
                continue;
            }

            let mut savepoint = tx.savepoint()?;
            let applied = apply_claimed(
                &savepoint,
                &blobs,
                &source,
                account.as_deref(),
                row,
                &action,
            );
            if let Ok((PimdirOutcome::Applied, overruled)) = applied {
                savepoint.commit()?;
                ran.applied += 1;
                ran.overruled.extend(overruled);
                continue;
            }
            // NOTE: rolled back before anything else (§15.2): the claimed
            // row is restored and what the apply wrote undone, then the
            // savepoint is released, the park or the retry below written
            // outside it. A rollback SQLite refuses, its transaction
            // gone with the failure, ends the run unapplied.
            savepoint.rollback()?;
            savepoint.commit()?;

            match applied {
                Ok((PimdirOutcome::Applied, _)) => unreachable!("an applied action is released"),
                Ok((PimdirOutcome::Unbound(_), _)) => {
                    unreachable!("an unbound action is applied or parked")
                }
                Ok((PimdirOutcome::Skipped, _)) => ran.skipped += 1,
                Ok((PimdirOutcome::Parked(reason), _)) => {
                    record_failure(&tx, row.id, Some(&reason))?;
                    ran.parked += 1;
                }
                Err(err) => {
                    if let (PimdirError::Io(io), Some(hash)) = (&err, &row.object_hash)
                        && io.kind() == io::ErrorKind::InvalidData
                    {
                        unsound.push(PimdirHash(hash.clone()));
                    }
                    match retryable(&err) && row.attempts + 1 < Self::MAX_ATTEMPTS {
                        true => {
                            record_failure(&tx, row.id, None)?;
                            ran.retried += 1;
                        }
                        false => {
                            record_failure(&tx, row.id, Some(&err.to_string()))?;
                            ran.parked += 1;
                        }
                    }
                }
            }
        }
        tx.commit().map_err(busy_or_sql)?;

        report.applied += ran.applied;
        report.parked += ran.parked;
        report.skipped += ran.skipped;
        report.retried += ran.retried;
        report.overruled.extend(ran.overruled);
        Ok(unsound)
    }

    /// Drops the receipts older than [`RECEIPT_DAYS`](Self::RECEIPT_DAYS)
    /// (§15.4), returning how many went.
    pub(crate) fn prune_receipts(&mut self) -> Result<usize, PimdirError> {
        self.store.lock.verify()?;
        let conn = &self.store.reader.conn;
        let before: String = conn.query_row_cached(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now', :age)",
            named_params! { ":age": format!("-{} days", Self::RECEIPT_DAYS) },
            |r| r.get(0),
        )?;
        conn.execute_cached(sql::PRUNE_RECEIPTS, named_params! { ":before": before })
            .map_err(busy_or_sql)
    }
}

/// Applies one action and deletes its row under the caller's savepoint,
/// the claim first (§15.2): a claim that deletes nothing is a row another
/// handle applied or a cancellation removed, and is skipped. The row's
/// receipt is recorded with it (§15.4). Answers
/// [`Applied`](PimdirOutcome::Applied) with the bodies a conflict policy
/// kept aside, for the caller to release the savepoint; any other answer,
/// and any error, is the caller's to roll back.
fn apply_claimed(
    tx: &Connection,
    blobs: &PimdirBlobs,
    own: &PimdirSourceId,
    account: Option<&str>,
    row: &PimdirQueueRow,
    action: &PimdirAction,
) -> Result<(PimdirOutcome, Vec<PimdirDrainOverruled>), PimdirError> {
    let collection = row.collection.as_str();
    let outcome = |outcome| Ok((outcome, Vec::new()));

    let claimed = tx
        .prepare_cached(sql::CLAIM_ACTION)?
        .query_row(named_params! { ":id": row.id }, |r| r.get::<_, i64>(0))
        .optional()?;
    if claimed.is_none() {
        return outcome(PimdirOutcome::Skipped);
    }

    // NOTE: the body is the column's (§15.3): read from it, never from a
    // path built off the payload, so a payload restating another parks.
    if let Some(reason) = restated(row, action) {
        return outcome(PimdirOutcome::Parked(reason));
    }

    if let PimdirAction::SetPerformer { capability, source } = action {
        match capability::set_performer(tx, collection, capability, source.as_deref()) {
            Err(PimdirError::Unsupported(refusal)) => {
                return outcome(PimdirOutcome::Parked(refusal.to_string()));
            }
            result => result?,
        }
        record_receipt(tx, row.id, &row.collection, None)?;
        return outcome(PimdirOutcome::Applied);
    }

    if let PimdirAction::SetProperty {
        seq,
        key,
        add,
        remove,
    } = action
    {
        if let Err(reason) = property::apply(tx, collection, *seq, key, remove, add)? {
            return outcome(PimdirOutcome::Parked(reason));
        }
        record_receipt(tx, row.id, &row.collection, Some(*seq))?;
        return outcome(PimdirOutcome::Applied);
    }

    // NOTE: the owner's backstop (§15.6): what a producer should have
    // refused is parked here rather than pushed and rejected later.
    match capability::gate(tx, blobs, collection, action, None) {
        Err(PimdirError::Unsupported(refusal)) => {
            return outcome(PimdirOutcome::Parked(refusal.to_string()));
        }
        result => result?,
    };

    let acting = acting_source(tx, own, collection)?;
    let (source, ops, staging) = match stage_action(tx, blobs, &acting, own, collection, action)? {
        Ok(staged) => staged,
        Err(PimdirOutcome::Unbound(link)) => {
            let kind = write::kind_of(tx, collection)?;
            if let Err(parked) = apply_unbound(tx, blobs, collection, &kind, &link, action)? {
                return outcome(parked);
            }
            if let Some(hash) = &row.object_hash {
                tx.execute_cached(
                    sql::ADJUST_REFCOUNT,
                    named_params! { ":delta": -1, ":hash": hash },
                )?;
            }
            record_receipt(tx, row.id, &row.collection, acted_on(action))?;
            return outcome(PimdirOutcome::Applied);
        }
        Err(other) => return outcome(other),
    };
    // NOTE: an add's item is the one its staged key names once the write
    // lands, read back for the receipt (§15.2).
    let created = match action {
        PimdirAction::Add { .. } => ops.iter().find_map(|op| match op {
            PimdirWriteOp::UpsertPlacement(placement) => placement.link_id.clone(),
            _ => None,
        }),
        _ => None,
    };
    // NOTE: the item the action names, read before the write moves it: a
    // remove of an item already gone names none (§15.2).
    let acted = match acted_on(action) {
        Some(seq) => tx
            .query_row_cached(
                sql::GET_ITEM,
                named_params! { ":collection": collection, ":seq": seq },
                |r| r.get::<_, i64>(0),
            )
            .optional()?,
        None => None,
    };
    // NOTE: a move or a copy names, in its receipt, the item it left in its
    // target, read back on the key it staged there (§15.2).
    let landed = match action {
        PimdirAction::Move { to, .. } | PimdirAction::Copy { to, .. } => {
            ops.iter().find_map(|op| match op {
                PimdirWriteOp::UpsertPlacement(placement) if placement.collection == *to => {
                    placement.link_id.clone().map(|link| (to.0.clone(), link))
                }
                _ => None,
            })
        }
        _ => created.clone().map(|link| (String::from(collection), link)),
    };
    let written = write::apply_staged(tx, blobs, &source, account, ops, staging.as_ref())?;
    // NOTE: the item an add supersedes is tombstoned under the savepoint
    // applying it, after its duplicate check parked nothing (§15.3).
    if let (
        PimdirAction::Add {
            supersedes: Some(superseded),
            ..
        },
        Some(link),
    ) = (action, &created)
    {
        let by = (collection, link);
        if let Err(parked) = supersede(tx, blobs, own, account, superseded, by)? {
            return outcome(parked);
        }
    }
    if let Some(hash) = &row.object_hash {
        tx.execute_cached(
            sql::ADJUST_REFCOUNT,
            named_params! { ":delta": -1, ":hash": hash },
        )?;
    }
    // NOTE: every receipt names the item its row acted on, the one it
    // created for an add, a move and a copy, so a producer reads the
    // refusals standing there (§15.2, §15.4).
    let seq = match landed {
        Some((target, link)) => tx
            .query_row_cached(
                sql::SEQ_BY_LINK,
                named_params! { ":collection": target, ":link_id": link.0 },
                |r| r.get::<_, i64>(0),
            )
            .optional()?,
        None => acted,
    };
    record_receipt(tx, row.id, &row.collection, seq)?;

    let overruled = written
        .overruled
        .into_iter()
        .map(|(_, link_id)| PimdirDrainOverruled {
            id: row.id,
            collection: row.collection.clone(),
            link_id,
        })
        .collect();
    Ok((PimdirOutcome::Applied, overruled))
}

/// The item an action names by its `seq`, which its receipt names
/// (§15.2): a `set-flags`, an `update`, a `remove`, and a `move` or a
/// `copy` whose create its target does not hold.
fn acted_on(action: &PimdirAction) -> Option<i64> {
    match action {
        PimdirAction::SetFlags { seq, .. }
        | PimdirAction::Update { seq, .. }
        | PimdirAction::Remove { seq, .. }
        | PimdirAction::Move { seq, .. }
        | PimdirAction::Copy { seq, .. } => Some(*seq),
        _ => None,
    }
}

/// Tombstones the item an `add` supersedes, inside the drain transaction
/// that applied the add, and records the pair (§15.3, `supersede_item`):
/// as a `remove` of it, staged as the source binding it, or retained at
/// once when no source binds it, nothing having a delete to push. An item
/// already gone is no failure, nor one the add itself revived under its
/// key; a remove that cannot be staged parks the whole action, its add
/// with it, the transaction dropped unapplied.
fn supersede(
    tx: &Connection,
    blobs: &PimdirBlobs,
    own: &PimdirSourceId,
    account: Option<&str>,
    superseded: &PimdirSupersedes,
    (by_collection, by_link): (&str, &PimdirLinkId),
) -> Result<Result<(), PimdirOutcome>, PimdirError> {
    let collection = superseded.collection.0.as_str();
    let item: Option<PimdirItem> = tx
        .query_row_cached(
            sql::GET_ITEM,
            named_params! { ":collection": collection, ":seq": superseded.seq },
            item_from_row,
        )
        .optional()?;
    let Some(item) = item else {
        return Ok(Ok(()));
    };
    if collection == by_collection && item.link_id == *by_link {
        return Ok(Ok(()));
    }

    let acting = acting_source(tx, own, collection)?;
    let remove = PimdirAction::Remove {
        seq: superseded.seq,
        if_match: None,
        resolves: None,
    };
    match stage_action(tx, blobs, &acting, own, collection, &remove)? {
        Ok((source, ops, _)) => {
            write::apply(tx, blobs, &source, account, ops)?;
        }
        Err(PimdirOutcome::Skipped | PimdirOutcome::Unbound(_)) => {
            tx.execute_cached(
                sql::RETAIN_ITEM,
                named_params! {
                    ":collection": collection,
                    ":link_id": item.link_id.0,
                    ":source": None::<&str>,
                },
            )?;
        }
        Err(outcome) => return Ok(Err(outcome)),
    }
    tx.execute_cached(
        sql::SUPERSEDE_ITEM,
        named_params! {
            ":collection": collection,
            ":link_id": item.link_id.0,
            ":by_collection": by_collection,
            ":by_link_id": by_link.0,
        },
    )?;
    Ok(Ok(()))
}

/// Whether a failure is the environment's rather than the store's (§15.2):
/// the database busy or a body unreadable is retried, everything else
/// parks the row.
fn retryable(err: &PimdirError) -> bool {
    match err {
        PimdirError::Busy | PimdirError::Io(_) => true,
        PimdirError::Sql(err) => err.is_busy(),
        _ => false,
    }
}

/// Why a row whose payload restates a body other than its
/// `queue.object` parks, naming both (§15.3), the column `NULL`
/// included; `None` for a row restating its own or carrying none.
fn restated(row: &PimdirQueueRow, action: &PimdirAction) -> Option<String> {
    let stated = match action {
        PimdirAction::Add { object, .. } => object.as_ref(),
        PimdirAction::Update { object, .. } => Some(object),
        _ => return None,
    };
    let stated = stated.map(PimdirHash::as_str);
    let column = row.object_hash.as_deref();
    if stated == column {
        return None;
    }

    Some(format!(
        "payload object {} is not the queued body {}",
        stated.unwrap_or("NULL"),
        column.unwrap_or("NULL"),
    ))
}

/// The body a queued `add` or `update` names, read whole and checked
/// against its name (§7) for its derivation. A body the blob store lacks,
/// or one failing its name, which is the same state, is a failure of the
/// environment (§15.2): an I/O error, `NotFound` or `InvalidData`, the
/// drain retries then parks, never an action applied over a body the store
/// does not hold. The drain moves a failing one into quarantine/ once the
/// row's transaction is rolled back.
fn queued_body(blobs: &PimdirBlobs, hash: &PimdirHash) -> Result<Vec<u8>, PimdirError> {
    if let Some(body) = blobs.get(hash)? {
        return Ok(body);
    }

    let (kind, reason) = match blobs.check(hash)? {
        PimdirBlobCheck::Missing => (io::ErrorKind::NotFound, "is missing from the blob store"),
        _ => (io::ErrorKind::InvalidData, "fails its name"),
    };
    Err(PimdirError::Io(io::Error::new(
        kind,
        format!("Queued body {} {reason}", hash.0),
    )))
}

/// The source an action on `collection` is applied as (§15.2): this
/// handle's own where it syncs the collection or nothing does yet, else
/// the first that does, so a store-wide drain binds no source to a
/// collection it never syncs.
fn acting_source(
    tx: &Connection,
    own: &PimdirSourceId,
    collection: &str,
) -> Result<PimdirSourceId, PimdirError> {
    let sources = collection_sources(tx, collection)?;
    Ok(write::syncing(own, &sources).unwrap_or_else(|| own.clone()))
}

/// The sources syncing `collection`, by a binding or a checkpoint.
fn collection_sources(tx: &Connection, collection: &str) -> Result<Vec<String>, PimdirError> {
    Ok(tx
        .prepare_cached(sql::COLLECTION_SOURCES)?
        .query_map(named_params! { ":collection": collection }, |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?)
}

/// The writes a queued action stages, the source they run as, and where a
/// copy or a move whose source does not sync its target stages its create
/// (SYNC §7).
type Staged = (PimdirSourceId, Vec<PimdirWriteOp>, Option<Staging>);

/// Stages the writes one queued action folds into the store (§15.3),
/// inside the drain transaction, and names the source they run as and,
/// for a `move` or a `copy` whose source does not sync its target, the
/// source its create is staged under, the drain's own `own` where it syncs
/// the target (SYNC §7).
///
/// An `add` stages the `Created` placement the engine's `Add` stages,
/// its summary derived from the body the producer wrote. Every other
/// kind resolves its `seq` to a placement and runs the mutate verb, so
/// the staging semantics stay the engine's: the acting source's placement
/// where it binds the item, else the first source's that does, a
/// store-wide drain answering for every source (§15.2). An absent item is
/// a remove's success and parks anything else (§15.3). A move or a copy
/// into a collection with no declared kind parks rather than ensuring a
/// collection nothing configured.
/// The create a queued `add` stages over what `source` holds of its key in
/// `collection` (STORAGE §9, SYNC §7), as [`pimdir_mutate`] stages an
/// `Add`'s: the source's own tombstone of the same message is revived
/// under the handle it is bound to, a binding pinning one, and one of
/// another message, or a live row, has the key minted over the provisional
/// handle the key derives, each minted key read in turn.
fn over_own_tombstone(
    tx: &Connection,
    collection: &PimdirCollectionId,
    source: &PimdirSourceId,
    create: PimdirPlacement,
) -> Result<PimdirPlacement, PimdirError> {
    let Some(hint) = create.link_id.clone() else {
        return Ok(create);
    };
    let handle = hint.provisional();
    let mut key = hint.clone();
    loop {
        let hub = write::read_hub(tx, &collection.0, Some(slice::from_ref(&key.0)))?;
        let mut held = hub.project(collection, source);
        write::retain_links(&hub, source, &mut held);
        let Some(holder) = held.into_iter().find(|p| p.link_id.as_ref() == Some(&key)) else {
            break;
        };
        let agrees = summary::same_message(holder.summary.as_ref(), create.summary.as_ref());
        if holder.status == PimdirStatus::Tombstone && agrees {
            return Ok(mutate::revived(holder, &create));
        }
        key = key.minted(&handle);
    }
    if key == hint {
        return Ok(create);
    }
    Ok(PimdirPlacement {
        handle: key.provisional(),
        link_id: Some(key),
        ..create
    })
}

fn stage_action(
    tx: &Connection,
    blobs: &PimdirBlobs,
    source: &PimdirSourceId,
    own: &PimdirSourceId,
    collection: &str,
    action: &PimdirAction,
) -> Result<Result<Staged, PimdirOutcome>, PimdirError> {
    let collection_id = PimdirCollectionId(collection.to_string());
    let kind = write::kind_of(tx, collection)?;

    if let PimdirAction::Move { to, .. } | PimdirAction::Copy { to, .. } = action
        && write::kind_of(tx, &to.0)?.is_empty()
    {
        return Ok(Err(PimdirOutcome::Parked(format!(
            "target collection has no declared kind: {}",
            to.0
        ))));
    }

    if let PimdirAction::Add {
        link_id,
        flags,
        object,
        ..
    } = action
    {
        let body = match object {
            Some(hash) => Some(queued_body(blobs, hash)?),
            None => None,
        };
        let derivation = body.as_ref().and_then(|body| summary::derive(&kind, body));
        let link = link_id
            .clone()
            .or_else(|| derivation.as_ref().map(|d| d.link_id.clone()));
        let Some(link) = link else {
            return Ok(Err(PimdirOutcome::Parked(
                "add carries no link id and none derives from its body".to_string(),
            )));
        };
        if let Some(body) = &body
            && link.as_str().starts_with("hash:")
            && link != summary::hash_key(body)
        {
            return Ok(Err(PimdirOutcome::Parked(format!(
                "add states {}, the key of other bytes than its body",
                link.0
            ))));
        }
        let live = tx
            .query_row_cached(
                sql::LIVE_ITEM_FOR_LINK,
                named_params! { ":collection": collection, ":link_id": link.0 },
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        if live.is_some() {
            return Ok(Err(PimdirOutcome::Parked(format!(
                "link id already present: {}",
                link.0
            ))));
        }
        let (summary, sort_key) = derivation
            .map(|d| (d.summary, d.sort_key))
            .unwrap_or_default();
        let create = PimdirPlacement {
            collection: collection_id.clone(),
            handle: link.provisional(),
            link_id: Some(link),
            object: object.clone(),
            level: match object {
                Some(_) => PimdirLevel::Full,
                None => PimdirLevel::Meta,
            },
            summary,
            sort_key,
            flags: flags.clone(),
            status: PimdirStatus::Created,
            conflict_revision: None,
            conflict_object: None,
            base: None,
            origin: None,
            server_object_id: None,
        };
        let create = over_own_tombstone(tx, &collection_id, source, create)?;
        return Ok(Ok((
            source.clone(),
            vec![PimdirWriteOp::UpsertPlacement(create)],
            None,
        )));
    }

    let (seq, removes) = match action {
        PimdirAction::SetFlags { seq, .. }
        | PimdirAction::Move { seq, .. }
        | PimdirAction::Copy { seq, .. }
        | PimdirAction::Update { seq, .. } => (*seq, false),
        PimdirAction::Remove { seq, .. } => (*seq, true),
        PimdirAction::Add { .. } => unreachable!("add staged above"),
        PimdirAction::SetPerformer { .. } => unreachable!("set-performer applied above"),
        PimdirAction::SetProperty { .. } => unreachable!("set-property applied above"),
        PimdirAction::Unknown { .. } => unreachable!("unknown kinds are skipped, never staged"),
    };
    let item: Option<PimdirItem> = tx
        .query_row_cached(
            sql::GET_ITEM,
            named_params! { ":collection": collection, ":seq": seq },
            item_from_row,
        )
        .optional()?;
    let Some(item) = item else {
        return if removes {
            Ok(Ok((source.clone(), Vec::new(), None)))
        } else {
            Ok(Err(PimdirOutcome::Parked(format!("unknown seq: {seq}"))))
        };
    };

    // NOTE: another write replaced the body this edit or this remove was
    // made over since its producer read it; applying it would drop that
    // write, or delete it unseen (§15.3).
    if let PimdirAction::Update {
        if_match: Some(read),
        ..
    }
    | PimdirAction::Remove {
        if_match: Some(read),
        ..
    } = action
        && item.object.as_ref() != Some(read)
    {
        let held = item
            .object
            .as_ref()
            .map_or("no body", |hash| hash.0.as_str());
        let what = match removes {
            true => "remove",
            false => "edit",
        };
        return Ok(Err(PimdirOutcome::Parked(format!(
            "body replaced since it was read: the {what} was made over {}, the item holds {held}",
            read.0
        ))));
    }

    // NOTE: a resolution runs through a conflicted binding whose diverging
    // body it names, when the item has one: its producer named every
    // conflict it showed and cannot know which binding the drain picks
    // (§15.2).
    let hub = write::read_hub(tx, collection, Some(slice::from_ref(&item.link_id.0)))?;
    let named = match action {
        PimdirAction::Update {
            resolves: Some(resolves),
            ..
        }
        | PimdirAction::Remove {
            resolves: Some(resolves),
            ..
        } => hub.items.get(&item.link_id).and_then(|shared| {
            shared
                .sources
                .iter()
                .find(|(_, binding)| {
                    binding.conflicted
                        && binding
                            .conflict_object
                            .as_ref()
                            .is_some_and(|body| resolves.contains(body))
                })
                .map(|(source, binding)| (source.clone(), binding.handle.clone()))
        }),
        _ => None,
    };
    let handle = match &named {
        Some((_, handle)) => Some(handle.0.clone()),
        None => tx
            .query_row_cached(
                sql::HANDLE_FOR_LINK,
                named_params! {
                    ":collection": collection,
                    ":link_id": item.link_id.0,
                    ":source": source.0,
                },
                |r| r.get::<_, String>(0),
            )
            .optional()?,
    };
    let (source, handle) = match handle {
        Some(handle) => (
            named.map_or_else(|| source.clone(), |(named, _)| named),
            PimdirHandle(handle),
        ),
        None => {
            bind_list(tx, "links", [&item.link_id.0])?;
            let bound = tx
                .query_row_cached(
                    sql::LOAD_BINDINGS_BY_LINK,
                    named_params! { ":collection": collection },
                    |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                )
                .optional()?;
            let Some((source, handle)) = bound else {
                // NOTE: an unbound item's update or remove takes
                // `resolves` on the terms a bound one does, its item's
                // conflict the only one it meets (§15.3).
                if let PimdirAction::Update { resolves, .. }
                | PimdirAction::Remove { resolves, .. } = action
                {
                    let met: Vec<Option<PimdirHash>> = hub
                        .items
                        .get(&item.link_id)
                        .filter(|shared| shared.conflicted)
                        .map(|shared| shared.conflict_object.clone())
                        .into_iter()
                        .collect();
                    if !mutate::resolved(&met, resolves.as_ref()) {
                        return Ok(Err(PimdirOutcome::Parked(unresolved(seq, &met, resolves))));
                    }
                }
                return unbound(tx, collection, seq, &item.link_id, action);
            };
            (PimdirSourceId(source), PimdirHandle(handle))
        }
    };
    let source = &source;

    let mutation = match action {
        PimdirAction::SetFlags { flags, base, .. } => PimdirMutation::SetFlags {
            handle,
            flags: flags.clone(),
            base: base.clone(),
        },
        PimdirAction::Remove {
            if_match, resolves, ..
        } => PimdirMutation::Remove {
            handle,
            if_match: if_match.clone(),
            resolves: resolves.clone(),
        },
        PimdirAction::Move { to, .. } => PimdirMutation::Move {
            handle,
            target: to.clone(),
        },
        PimdirAction::Copy { to, .. } => PimdirMutation::Copy {
            handle,
            target: to.clone(),
        },
        PimdirAction::Update {
            object,
            if_match,
            resolves,
            ..
        } => {
            let derivation = summary::derive(&kind, &queued_body(blobs, object)?);
            let (summary, sort_key) = match derivation {
                Some(derivation) => (derivation.summary, Some(derivation.sort_key)),
                None => (None, None::<PimdirSortKey>),
            };
            PimdirMutation::Edit {
                overrule: false,
                handle,
                // NOTE: the body already sits in the blob store, indexed
                // and pinned at enqueue; the op is stripped below.
                object: PimdirObject {
                    hash: object.clone(),
                    size: 0,
                },
                body: Vec::new(),
                summary,
                sort_key,
                if_match: if_match.clone(),
                resolves: resolves.clone(),
            }
        }
        PimdirAction::Add { .. } => unreachable!("add staged above"),
        PimdirAction::SetPerformer { .. } => unreachable!("set-performer applied above"),
        PimdirAction::SetProperty { .. } => unreachable!("set-property applied above"),
        PimdirAction::Unknown { .. } => unreachable!("unknown kinds are skipped, never staged"),
    };

    let sources = match mutation.create_target() {
        Some(target) => collection_sources(tx, &target.0)?,
        None => Vec::new(),
    };
    let staging = mutation
        .create_target()
        .and_then(|target| Staging::of(source, own, target, &sources));
    let mut params = PimdirMutateParams::new(collection_id, mutation);
    params.syncs_target = sources.contains(&source.0);
    params.target_synced = !sources.is_empty();
    let mutate = pin!(pimdir_mutate(Io::<PimdirStoreSeam>::new(), params));
    let mut pump = Pump::<PimdirStoreSeam, _, _>::new(mutate, ReadBufferNone::default());

    let mut edited = Some(hub);
    loop {
        let (request, answer) = match pump.resume() {
            PumpState::Yielded { request, answer } => (request, answer),
            PumpState::Complete(Ok(_)) => {
                return Ok(Err(PimdirOutcome::Parked(
                    "unexpected mutate state: completed without a write".into(),
                )));
            }
            PumpState::Complete(Err(err)) => {
                return Ok(Err(PimdirOutcome::Parked(err.to_string())));
            }
        };
        let loaded = match request {
            PimdirStoreYield::Load(params) => match edited.take() {
                Some(hub) => load_edited(hub, &params.collection, source),
                None => load_target(tx, params, source, staging.as_ref())?,
            },
            PimdirStoreYield::Write(ops) => {
                let ops = ops
                    .into_iter()
                    .filter(|op| !matches!(op, PimdirWriteOp::StoreObject { .. }))
                    .collect();
                return Ok(Ok((source.clone(), ops, staging)));
            }
            PimdirStoreYield::Lookup(_) | PimdirStoreYield::Verify(_) => {
                return Ok(Err(PimdirOutcome::Parked(
                    "unexpected mutate state: neither a load nor a write".into(),
                )));
            }
        };
        answer.reply(PimdirStoreOutput::Load(loaded));
    }
}

/// The collection a staged edit is made in, from the hub already read:
/// every placement `source` projects, whatever the edit selects, with the
/// conflicts standing on them.
fn load_edited(
    hub: PimdirHub,
    collection: &PimdirCollectionId,
    source: &PimdirSourceId,
) -> PimdirLoaded {
    let placements = hub.project(collection, source);
    let conflicted = hub.conflicted(&placements);
    PimdirLoaded {
        placements,
        conflicted,
        ..Default::default()
    }
}

/// What a copy or a move reads of its target for the identity it carries,
/// as the source `staging` names there.
fn load_target(
    tx: &Connection,
    params: PimdirCollectionLoadParams,
    source: &PimdirSourceId,
    staging: Option<&Staging>,
) -> Result<PimdirLoaded, PimdirError> {
    let PimdirCollectionLoadParams {
        collection,
        selection,
    } = params;
    let links = match &selection {
        PimdirLoadSelection::Links(links) => links.iter().map(|l| l.0.clone()).collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    let hub = write::read_hub(tx, &collection.0, Some(&links))?;
    let theirs = staging
        .filter(|staging| staging.target == collection)
        .map_or(source, |staging| &staging.source);
    let mut placements = hub.project(&collection, theirs);
    if matches!(selection, PimdirLoadSelection::Links(_)) {
        write::retain_links(&hub, theirs, &mut placements);
    }
    Ok(PimdirLoaded {
        placements,
        ..Default::default()
    })
}

/// Why an `update` or a `remove` of item `seq` parks over the conflict it
/// `met`, or over none, its resolution naming another (§15.3): the
/// `conflict-unresolved` refusal of the engine's `Edit` and `Remove`
/// (SYNC §7), for an item no source binds.
fn unresolved(seq: i64, met: &[Option<PimdirHash>], resolves: &Option<Vec<PimdirHash>>) -> String {
    let resolves = match resolves {
        Some(resolves) => mutate::names(resolves.iter().map(Some)),
        None => String::from("none stated"),
    };
    match met.is_empty() {
        true => format!(
            "item {seq} states a resolution of {resolves} and meets no conflict, settled already"
        ),
        false => format!(
            "item {seq} meets a conflict over {} its resolution does not name ({resolves})",
            mutate::names(met.iter().map(Option::as_ref)),
        ),
    }
}

/// What a drain does with an action on an item no source binds (§15.2,
/// §15.3): the store's alone to settle, never skipped, which would leave
/// the row pending forever. A `remove` retains it, a delete nobody pushes.
/// In a collection no source syncs, an item kept on the device (§14.3),
/// an `update` and a `set-flags` apply to the store; a `move` or a `copy`,
/// and anything on an unbound item of a synced collection, park.
fn unbound(
    tx: &Connection,
    collection: &str,
    seq: i64,
    link: &PimdirLinkId,
    action: &PimdirAction,
) -> Result<Result<Staged, PimdirOutcome>, PimdirError> {
    let synced = tx
        .prepare_cached(sql::COLLECTION_SOURCES)?
        .exists(named_params! { ":collection": collection })?;
    let outcome = match action {
        PimdirAction::Remove { .. } => PimdirOutcome::Unbound(link.clone()),
        PimdirAction::Update { .. } | PimdirAction::SetFlags { .. } if !synced => {
            PimdirOutcome::Unbound(link.clone())
        }
        PimdirAction::Move { .. } | PimdirAction::Copy { .. } if !synced => {
            PimdirOutcome::Parked(format!(
                "item {seq} is kept on the device, bound by no source: write it into the target instead"
            ))
        }
        _ => PimdirOutcome::Parked(format!("no source binds item {seq}")),
    };
    Ok(Err(outcome))
}

/// Applies an action on an item no source binds to the store alone, as
/// [`unbound`] judged it: a `remove` retains it, `retained_by` naming no
/// source since none removed it (§13), settling the item's conflict its
/// `resolves` names, a `set-flags` sets its flags, as a change when it
/// states `base` and parking over an unknown set, an `update` writes its
/// new body as `put_item` does, its flags kept and its summary derived
/// again; a body deriving no summary, or another key, parks. An `if_match`
/// and a `resolves` were checked by [`stage_action`] before the item was
/// found unbound (§15.3).
fn apply_unbound(
    tx: &Connection,
    blobs: &PimdirBlobs,
    collection: &str,
    kind: &str,
    link: &PimdirLinkId,
    action: &PimdirAction,
) -> Result<Result<(), PimdirOutcome>, PimdirError> {
    match action {
        PimdirAction::Remove { resolves, .. } => {
            // NOTE: a resolution reaching here names the item's conflict,
            // which it settles as it deletes, the item keeping its body
            // (§15.3, SYNC §7); any other met none.
            if resolves.is_some() {
                write::settle_unbound(tx, collection, link)?;
            }
            tx.execute_cached(
                sql::RETAIN_ITEM,
                named_params! {
                    ":collection": collection,
                    ":link_id": link.0,
                    ":source": None::<&str>,
                },
            )?;
        }
        PimdirAction::SetFlags { flags, base, .. } => {
            if !write::set_unbound_flags(tx, collection, link, flags, base.as_ref())? {
                return Ok(Err(PimdirOutcome::Parked(format!(
                    "item {} holds an unknown flag set, which a change stating its base cannot apply to",
                    link.0
                ))));
            }
        }
        PimdirAction::Update { object, .. } => {
            let body = queued_body(blobs, object)?;
            let Some(derivation) = summary::derive(kind, &body) else {
                return Ok(Err(PimdirOutcome::Parked(format!(
                    "body {} derives no summary for a {kind} item",
                    object.0
                ))));
            };
            if derivation.link_id != *link {
                return Ok(Err(PimdirOutcome::Parked(format!(
                    "body {} names item {}, not {}",
                    object.0, derivation.link_id.0, link.0
                ))));
            }
            let object = PimdirObject {
                hash: object.clone(),
                size: body.len(),
            };
            write::put_unbound(tx, collection, &object, derivation)?;
        }
        _ => unreachable!("only a remove, a set-flags or an update is unbound"),
    }
    Ok(Ok(()))
}

/// `action` with the key an `add` stating none was checked under written
/// into it (§15.3), so a later `add` of the same key meets it as a pending
/// duplicate and the drain applies it under that key.
fn keyed(action: PimdirAction, fresh: Option<&PimdirLinkId>) -> PimdirAction {
    match (action, fresh) {
        (
            PimdirAction::Add {
                link_id: None,
                flags,
                object,
                supersedes,
            },
            Some(fresh),
        ) => PimdirAction::Add {
            link_id: Some(fresh.clone()),
            flags,
            object,
            supersedes,
        },
        (action, _) => action,
    }
}
