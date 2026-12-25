//! # Changes and writes
//!
//! The outbound [`PimdirChange`] the engine asks the consumer to push to
//! the remote, and the inbound [`PimdirWriteOp`] it asks it to persist.
//!
//! A move is two halves, a create in the target and a remove of the
//! source, each derived by its own collection's sync in either order
//! (SYNC §5). Both can deliver the item: the create by a copy from its
//! origin or an upload of the stored body, the remove by relocating into
//! the destination the store derives from the pending create. The remove
//! carries the link id its destination receives, so a connector
//! relocates only while the destination lacks it, and none when the
//! create is minted beside a copy the target already held. A relocated
//! member lands the create when the target's listing names it (SYNC §6).
//!
//! Neither half may be dropped for the other. A create holding neither an
//! origin nor a body cannot deliver and stays visibly pending.

use alloc::{collections::BTreeSet, format, string::String, vec::Vec};

use crate::{
    collection::{PimdirCheckpoint, PimdirCollectionId, PimdirCursor, PimdirScope},
    object::{PimdirHash, PimdirObject},
    placement::{
        PimdirFlags, PimdirHandle, PimdirLinkId, PimdirOrigin, PimdirPlacement, PimdirSuperseded,
    },
};

/// A change to push to the remote: what to do, and the key naming it.
///
/// Pushes are at-least-once: a crash between a serviced push and its
/// recording write replays the change, within one
/// [`PIMDIR_SYNC_PUSH_CHUNK`](crate::sync::PIMDIR_SYNC_PUSH_CHUNK), keyed
/// the same.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirChange {
    /// What the remote is asked to do.
    pub kind: PimdirChangeKind,
    /// The idempotency key naming this change, derived by [`new`](Self::new).
    pub key: PimdirChangeKey,
}

impl PimdirChange {
    /// Keys `kind` in `collection`, the only way a change is made.
    pub fn new(collection: &PimdirCollectionId, kind: PimdirChangeKind) -> Self {
        let key = kind.key(collection);

        Self { kind, key }
    }

    /// The member this change acts on.
    pub fn handle(&self) -> &PimdirHandle {
        match &self.kind {
            PimdirChangeKind::Add { handle, .. } => handle,
            PimdirChangeKind::Remove { handle, .. } => handle,
            PimdirChangeKind::SetFlags { handle, .. } => handle,
            PimdirChangeKind::Update { handle, .. } => handle,
        }
    }
}

/// What a [`PimdirChange`] asks the remote to do.
///
/// Membership is add or remove only. An add reuses a server-side copy or
/// move when it carries an [`PimdirOrigin`], else it uploads the stored
/// body. How a move splits into both is in the module header.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PimdirChangeKind {
    /// Add a member under a provisional `handle` the push reconciles.
    ///
    /// The server-assigned handle comes back in the
    /// [push result](crate::remote::PimdirPushResult::assigned).
    Add {
        /// The provisional handle the member is staged under locally.
        handle: PimdirHandle,
        /// The item identity when resolved, telling a retried add it landed.
        ///
        /// The store's key: a connector naming it to its server strips its
        /// one leading `esc:` ([`PimdirLinkId::stated`], STORAGE §9).
        link_id: Option<PimdirLinkId>,
        /// The flag set to create the member with.
        ///
        /// A server-side copy may inherit the source flags instead, the
        /// skew reconciling on the next sync.
        flags: PimdirFlags,
        /// Where the body already lives, `None` for an append of `object`.
        ///
        /// When the origin is gone a consumer holding `object` may upload
        /// it instead; without a body, rejecting keeps the create pending.
        origin: Option<PimdirOrigin>,
        /// The member it may be moved from, `None` for no such member.
        ///
        /// Outside the key (SYNC §4): a create delivered by a move or by an
        /// upload is one change.
        supersedes: Option<PimdirSuperseded>,
        /// The stored body to upload when there is no `origin`.
        object: Option<PimdirHash>,
    },
    /// Remove a member, relocating it into `to` when set.
    ///
    /// A connector that cannot relocate MUST reject the change rather
    /// than delete (SYNC §4): the destination has not received the member
    /// yet. The disposal of a plain delete (expunge, trash) is the
    /// consumer's policy.
    Remove {
        /// The member to remove.
        handle: PimdirHandle,
        /// The destination the store derived for the tombstone (SYNC §3),
        /// or `None` for a delete.
        to: Option<PimdirCollectionId>,
        /// The item identity when resolved, the delivery key of a move.
        ///
        /// A `to` already holding it was served by the move's other half,
        /// so the remove is a plain delete. `None` when the destination's
        /// create is minted: `to` held the identity before the move. The
        /// store's key, read on a server as [`PimdirLinkId::stated`].
        link_id: Option<PimdirLinkId>,
        /// The last-synced revision as a precondition (a WebDAV If-Match).
        if_match: Option<String>,
    },
    /// Add and remove flags, leaving every other flag the member holds
    /// (SYNC §4), so a flag the server changed after the listing survives.
    ///
    /// Derived from the flag merge against the set the source holds, the
    /// one the run listed, else the base: `add` what the placement carries
    /// and that set lacks, `remove` what that set carries and the
    /// placement lacks. A connector applies both as deltas (an IMAP `STORE
    /// +FLAGS` and `-FLAGS`, a JMAP keyword patch), never as a
    /// replacement.
    SetFlags {
        /// The member to update.
        handle: PimdirHandle,
        /// The flags to add.
        add: BTreeSet<String>,
        /// The flags to remove.
        remove: BTreeSet<String>,
    },
    /// Replace a member's content in place with a locally edited body.
    Update {
        /// The member to update.
        handle: PimdirHandle,
        /// The hash of the new body in the object store.
        object: PimdirHash,
        /// The last-synced revision as a precondition (a WebDAV If-Match).
        if_match: Option<String>,
    },
}

impl PimdirChangeKind {
    /// Derives this kind's idempotency key in `collection` (SYNC §4).
    ///
    /// The key covers the collection, the handle, the kind as `add`,
    /// `remove`, `set-flags` or `update`, and the target state the change
    /// makes true. A precondition is not part of it: a retry of one
    /// operation is one operation.
    fn key(&self, collection: &PimdirCollectionId) -> PimdirChangeKey {
        let handle = match self {
            Self::Add { handle, .. } => handle,
            Self::Remove { handle, .. } => handle,
            Self::SetFlags { handle, .. } => handle,
            Self::Update { handle, .. } => handle,
        };

        let mut digest = PimdirChangeDigest::new();

        digest
            .field(collection.as_str().as_bytes())
            .field(handle.as_str().as_bytes());

        match self {
            Self::Add {
                link_id,
                flags,
                origin,
                object,
                ..
            } => {
                digest
                    .field(b"add")
                    .option(link_id.as_ref().map(|link| link.as_str().as_bytes()))
                    .flags(flags);
                match origin {
                    Some(origin) => digest
                        .field(b"1")
                        .field(origin.collection.as_str().as_bytes())
                        .field(origin.handle.as_str().as_bytes()),
                    None => digest.field(b"0"),
                }
                .option(object.as_ref().map(|hash| hash.as_str().as_bytes()));
            }
            Self::Remove { to, .. } => {
                digest
                    .field(b"remove")
                    .option(to.as_ref().map(|to| to.as_str().as_bytes()));
            }
            Self::SetFlags { add, remove, .. } => {
                digest.field(b"set-flags").set(add).set(remove);
            }
            Self::Update { object, .. } => {
                digest.field(b"update").field(object.as_str().as_bytes());
            }
        }

        digest.finish()
    }
}

crate::pimdir_id! {
    /// The idempotency key naming a derived change.
    ///
    /// Sixteen lowercase hexadecimal characters, opaque to the engine. A
    /// consumer records the keys it applied and recognises a replay.
    PimdirChangeKey, Ord, PartialOrd, Hash,
}

/// The digest a [`PimdirChangeKind`] is folded into to key it.
///
/// FNV-1a, sixty-four bits, over fields each followed by one `0x00`
/// byte, as SYNC §4 fixes it so two engines over one store key one
/// change alike: an idempotency key needs determinism, not resistance
/// to a forged collision.
struct PimdirChangeDigest(u64);

impl PimdirChangeDigest {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;

    fn new() -> Self {
        Self(Self::OFFSET)
    }

    /// Folds one field in, terminated so two splits of one byte string differ.
    fn field(&mut self, bytes: &[u8]) -> &mut Self {
        for byte in bytes.iter().chain(&[0]) {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }

        self
    }

    /// Folds an optional field in, presence keying on its own.
    fn option(&mut self, bytes: Option<&[u8]>) -> &mut Self {
        match bytes {
            Some(bytes) => self.field(b"1").field(bytes),
            None => self.field(b"0"),
        }
    }

    /// Folds a flag set in: `unknown`, or `known`, the count in decimal
    /// ASCII, then each flag in code point order (SYNC §4).
    fn flags(&mut self, flags: &PimdirFlags) -> &mut Self {
        match flags.known() {
            Some(flags) => self.set(flags),
            None => self.field(b"unknown"),
        }
    }

    /// Folds a known flag set in: `known`, the count in decimal ASCII,
    /// then each flag in code point order (SYNC §4).
    fn set(&mut self, flags: &BTreeSet<String>) -> &mut Self {
        let count = format!("{}", flags.len());
        self.field(b"known").field(count.as_bytes());
        for flag in flags {
            self.field(flag.as_bytes());
        }

        self
    }

    fn finish(&self) -> PimdirChangeKey {
        PimdirChangeKey::from(format!("{:016x}", self.0))
    }
}

/// Why a placement is being dropped.
///
/// A storage sharing one item across sources (a [hub](crate::hub)) has to
/// tell the two apart, or a housekeeping drop becomes a delete elsewhere.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirDropReason {
    /// The item is gone, a confirmed delete or a vanished member.
    Deleted,
    /// Only this row is gone: a provisional handle an accepted add replaced.
    Superseded,
    /// Only this row is gone: a handle a rebuild renumbered (SYNC §8), which
    /// is also the storage's signal to bump the collection's generation.
    Rekeyed,
}

/// A write to persist in local storage, applied atomically per batch.
///
/// A placement references an object once per pointing field (its own
/// `object` and its base's). The consumer counts references by diffing an
/// upsert against the row it replaces, and may collect an unreferenced one.
// NOTE: upserts dominate every batch, so boxing the placement would only
// add indirection on the hot variant.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PimdirWriteOp {
    /// Insert or replace a placement.
    UpsertPlacement(PimdirPlacement),
    /// Drop a placement.
    DropPlacement {
        /// The owning collection.
        collection: PimdirCollectionId,
        /// The handle to drop.
        handle: PimdirHandle,
        /// Whether the item itself is gone, or only this row of it.
        reason: PimdirDropReason,
    },
    /// Record a create delivered (SYNC §2, §4): the binding the source holds
    /// under the provisional `handle`, whose add was accepted with no handle
    /// or into which a relocation was accepted, gains a base naming nothing,
    /// so it derives nothing until the page naming its member lands it. A
    /// binding holding a base, or none under the handle, is left as it is.
    DeliverPlacement {
        /// The collection holding the create, a relocation's destination.
        collection: PimdirCollectionId,
        /// The create's provisional handle.
        handle: PimdirHandle,
    },
    /// Land a relocation's destination create on the handle the relocation
    /// stated (SYNC §4): a `Superseded` drop of the provisional `handle`,
    /// the binding moved to `landed`, its base `flags`, the item's body
    /// and `revision`. A binding holding a base naming anything, or none
    /// under `handle`, is left as it is; one whose `landed` the source
    /// already binds in the collection is recorded delivered instead.
    LandPlacement {
        /// The collection holding the create, the relocation's destination.
        collection: PimdirCollectionId,
        /// The create's provisional handle.
        handle: PimdirHandle,
        /// The handle the relocation stated its member has there.
        landed: PimdirHandle,
        /// The flags the relocated member carries: the base of the member
        /// removed, a relocation keeping the flags the server held, so a
        /// set staged on the create and not pushed yet stays owed.
        flags: PimdirFlags,
        /// The revision the outcome stated, `None` for mail.
        revision: Option<String>,
    },
    /// Record a refusal (SYNC §4, §5): the remote refused for good the
    /// change keyed `key` the source pushed for its binding under
    /// `handle`, giving `reason`. The binding keeps it, replacing one
    /// standing there, and the engine holds that change while it derives
    /// it under the same key; a handle nothing binds records nothing. The
    /// storage scrubs the reason of credentials before it keeps it
    /// (STORAGE §18).
    RefusePlacement {
        /// The collection holding the binding.
        collection: PimdirCollectionId,
        /// The handle the refused change was pushed for.
        handle: PimdirHandle,
        /// The idempotency key of the refused change (SYNC §4).
        key: PimdirChangeKey,
        /// The text the remote gave.
        reason: String,
    },
    /// Clear the refusal standing on the binding under `handle` (SYNC §5),
    /// whose push the remote accepted: what an accepted push writes before
    /// it moves the binding. A binding standing under none is left as it
    /// is.
    ClearRefusal {
        /// The collection holding the binding.
        collection: PimdirCollectionId,
        /// The handle whose push was accepted.
        handle: PimdirHandle,
    },
    /// Store an object body.
    ///
    /// Storing takes no reference: the pointing upsert may ride in a later
    /// batch, so a storage must not collect the object at the commit.
    StoreObject {
        /// The object metadata.
        object: PimdirObject,
        /// The body bytes, `None` when the consumer persisted them already.
        body: Option<Vec<u8>>,
    },
    /// Set a collection's sync checkpoint.
    SetCheckpoint {
        /// The collection to checkpoint.
        collection: PimdirCollectionId,
        /// The new checkpoint.
        checkpoint: PimdirCheckpoint,
    },
    /// Open a round over `scope`, drawing its id (SYNC §5): first in the
    /// batch of the round's first page.
    OpenRound {
        /// The collection the round lists.
        collection: PimdirCollectionId,
        /// The scope it lists.
        scope: PimdirScope,
        /// Whether it lists only the band a coverage lacks, which infers
        /// no delete of an undated member (SYNC §5).
        band: bool,
    },
    /// Stamp the bindings of the handles a page listed with the open
    /// round's id, after the page's upserts, so the round's last page
    /// finds absent what no page stamped (SYNC §5).
    Stamp {
        /// The collection the round lists.
        collection: PimdirCollectionId,
        /// The handles the page listed.
        handles: Vec<PimdirHandle>,
    },
    /// Land a page's resume cursor, and the checkpoint it carried when it
    /// carried one, the round staying open (SYNC §5). A delta head lands
    /// its checkpoint with no cursor, keeping the one a page landed: a
    /// head never moves the round's cursor.
    SetRoundCursor {
        /// The collection the round lists.
        collection: PimdirCollectionId,
        /// Where the next page resumes, `None` keeping the one an earlier
        /// page landed.
        cursor: Option<PimdirCursor>,
        /// The checkpoint the page carried, `None` keeping an earlier one.
        checkpoint: Option<PimdirCheckpoint>,
    },
    /// Close the open round (SYNC §5): its checkpoint becomes the
    /// source's and `coverage` its coverage, stamped now. Last in the
    /// write after the last chunk.
    CloseRound {
        /// The collection the round listed.
        collection: PimdirCollectionId,
        /// The coverage it leaves: the round's scope, or for a band round
        /// the span of the band and the coverage it adjoins.
        coverage: PimdirScope,
        /// The checkpoint the last page carried, `None` landing the one an
        /// earlier page carried, else keeping the source's.
        checkpoint: Option<PimdirCheckpoint>,
    },
    /// Restate a coverage narrower than the one held, a delta under a
    /// scope inside it maintaining no more (SYNC §5); beside the delta's
    /// checkpoint.
    SetCoverage {
        /// The collection whose coverage narrows.
        collection: PimdirCollectionId,
        /// The narrower scope.
        scope: PimdirScope,
    },
    /// Keep the diverging bodies the next upsert of `handle` settles and
    /// does not adopt, the binding's `conflict_object` then the item's,
    /// each as a retained item reported overruled (SYNC §7, §9): what an
    /// overruling [`Edit`](crate::mutate::PimdirMutation::Edit) stages
    /// before its upsert. A conflict holding no diverging body yet refuses
    /// the write.
    Overrule {
        /// The collection holding the placement.
        collection: PimdirCollectionId,
        /// The placement whose conflict the next upsert settles.
        handle: PimdirHandle,
    },
    /// Settle the item's conflict by the next upsert of `handle`, a
    /// person's resolution (SYNC §7): the item takes the upsert's body
    /// whatever body it keeps, or keeps its own when that upsert is a
    /// tombstone's, which adopts none, `items.conflicted` cleared and its
    /// `conflict_object` released, keeping nothing it discards. What a
    /// person's resolution, an [`Edit`](crate::mutate::PimdirMutation::Edit)
    /// or a [`Remove`](crate::mutate::PimdirMutation::Remove) stating
    /// `resolves` that names the item's diverging body, stages before its
    /// upsert; an item in no conflict ignores it.
    Settle {
        /// The collection holding the placement.
        collection: PimdirCollectionId,
        /// The placement whose item's conflict the next upsert settles.
        handle: PimdirHandle,
    },
}

#[cfg(test)]
mod tests {
    use alloc::{collections::BTreeSet, string::String, vec, vec::Vec};

    use crate::{
        change::{PimdirChange, PimdirChangeKey, PimdirChangeKind},
        collection::PimdirCollectionId,
        object::PimdirHash,
        placement::{PimdirFlags, PimdirHandle, PimdirLinkId, PimdirOrigin},
    };

    fn key(collection: &PimdirCollectionId, kind: PimdirChangeKind) -> PimdirChangeKey {
        PimdirChange::new(collection, kind).key
    }

    fn set_flags(handle: &str, add: &[&str], remove: &[&str]) -> PimdirChangeKind {
        PimdirChangeKind::SetFlags {
            handle: PimdirHandle::from(handle),
            add: add.iter().map(|flag| String::from(*flag)).collect(),
            remove: remove.iter().map(|flag| String::from(*flag)).collect(),
        }
    }

    fn update(handle: &str, object: &str, if_match: Option<&str>) -> PimdirChangeKind {
        PimdirChangeKind::Update {
            handle: PimdirHandle::from(handle),
            object: PimdirHash::from(object),
            if_match: if_match.map(String::from),
        }
    }

    #[test]
    fn the_same_derived_change_keys_the_same() {
        let inbox = PimdirCollectionId::from("inbox");

        assert_eq!(
            key(&inbox, set_flags("1", &["seen"], &[])),
            key(&inbox, set_flags("1", &["seen"], &[])),
        );
    }

    #[test]
    fn a_key_separates_collection_handle_kind_and_target_state() {
        let inbox = PimdirCollectionId::from("inbox");
        let archive = PimdirCollectionId::from("archive");

        let keys: Vec<PimdirChangeKey> = vec![
            key(&inbox, set_flags("1", &["seen"], &[])),
            key(&archive, set_flags("1", &["seen"], &[])),
            key(&inbox, set_flags("2", &["seen"], &[])),
            key(&inbox, set_flags("1", &["flagged"], &[])),
            key(&inbox, set_flags("1", &[], &["seen"])),
            key(&inbox, set_flags("1", &[], &[])),
            key(&inbox, set_flags("1", &["seen"], &["flagged"])),
            key(&inbox, set_flags("1", &["flagged"], &["seen"])),
            key(&inbox, update("1", "aaa", None)),
            key(&inbox, update("1", "bbb", None)),
            key(
                &inbox,
                PimdirChangeKind::Remove {
                    handle: PimdirHandle::from("1"),
                    to: None,
                    link_id: None,
                    if_match: None,
                },
            ),
            key(
                &inbox,
                PimdirChangeKind::Remove {
                    handle: PimdirHandle::from("1"),
                    to: Some(archive.clone()),
                    link_id: None,
                    if_match: None,
                },
            ),
            key(
                &inbox,
                PimdirChangeKind::Add {
                    handle: PimdirHandle::from("1"),
                    link_id: None,
                    flags: PimdirFlags::default(),
                    origin: None,
                    supersedes: None,
                    object: None,
                },
            ),
            key(
                &inbox,
                PimdirChangeKind::Add {
                    handle: PimdirHandle::from("1"),
                    link_id: Some(PimdirLinkId::from("mid")),
                    flags: PimdirFlags::default(),
                    origin: None,
                    supersedes: None,
                    object: None,
                },
            ),
            key(
                &inbox,
                PimdirChangeKind::Add {
                    handle: PimdirHandle::from("1"),
                    link_id: None,
                    flags: PimdirFlags::default(),
                    origin: Some(PimdirOrigin {
                        collection: archive.clone(),
                        handle: PimdirHandle::from("9"),
                    }),
                    supersedes: None,
                    object: None,
                },
            ),
            key(
                &inbox,
                PimdirChangeKind::Add {
                    handle: PimdirHandle::from("1"),
                    link_id: None,
                    flags: PimdirFlags::default(),
                    origin: None,
                    supersedes: None,
                    object: Some(PimdirHash::from("aaa")),
                },
            ),
        ];

        let distinct: BTreeSet<&PimdirChangeKey> = keys.iter().collect();
        assert_eq!(distinct.len(), keys.len(), "keys collided: {keys:?}");
    }

    /// The keys vectors/sync/02, 05 and 20 carry, derived from SYNC §4.
    #[test]
    fn the_derivation_reproduces_the_vectors_keys() {
        let inbox = PimdirCollectionId::from("INBOX");

        assert_eq!(
            key(&inbox, set_flags("10", &["\\Flagged"], &[])),
            PimdirChangeKey::from("892471aec94fc225"),
        );
        assert_eq!(
            key(
                &inbox,
                PimdirChangeKind::Remove {
                    handle: PimdirHandle::from("10"),
                    to: None,
                    link_id: Some(PimdirLinkId::from("basic-1@example.org")),
                    if_match: None,
                },
            ),
            PimdirChangeKey::from("9b90204e8846afa8"),
        );
        assert_eq!(
            key(
                &inbox,
                PimdirChangeKind::Remove {
                    handle: PimdirHandle::from("10"),
                    to: Some(PimdirCollectionId::from("Archive")),
                    link_id: Some(PimdirLinkId::from("basic-1@example.org")),
                    if_match: None,
                },
            ),
            PimdirChangeKey::from("6dc3500bff3aa6fb"),
        );
    }

    #[test]
    fn a_precondition_is_not_part_of_the_key() {
        let inbox = PimdirCollectionId::from("inbox");
        let keyed = key(&inbox, update("1", "aaa", None));

        assert_eq!(key(&inbox, update("1", "aaa", Some("r1"))), keyed);
        assert_eq!(key(&inbox, update("1", "aaa", Some("r2"))), keyed);
    }
}
